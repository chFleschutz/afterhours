//! The driver: it handles the owner's commands and takes the issues of the queued milestones,
//! up to [`DashboardState::parallel`] at once, through their steps (worktree, implement,
//! review, CI, merge or hand over) as the design doc's "Picking issues", "Each issue",
//! "Merging" and "Safety and failures" sections describe. Between issues it merges what the
//! merge gate lets through, retargets PRs whose base PR merged and removes the worktrees of
//! merged PRs.
//!
//! The tasks that share the work: the driver task owns the state and the run log and applies
//! commands, reads and the worker's events. The poller reads the queued milestones from
//! GitHub every `interval`, and at once when the queue changes, an issue ends or the owner
//! asks. The worker picks the next issues while fewer than the owner's limit run, and starts
//! one task per issue, which runs its sessions through the [`Runner`] and reports each step;
//! it idles until the next read when nothing is ready.
//!
//! [`apply`], [`apply_read`], [`apply_event`], [`implement_outcome`], [`ci_next`] and
//! [`merge_gate`] are the pure rules. The driver task writes the effect of every command and
//! event to the run log before it publishes the new state, so a restarted daemon shows the
//! same dashboard and resumes the interrupted steps. What GitHub decides is not written: the
//! next read brings it back.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::{self, JoinSet};

use crate::client::now_unix;
use crate::config::ISSUE_PLACEHOLDER;
use crate::github::{
    CiStatus, CommentText, Github, Issue, MergeMethod, MergeState, PrState, PullRequest,
};
use crate::model::{
    DashboardState, IssueRef, MAX_PARALLEL, MilestoneInfo, MilestoneState, NeedsYouItem,
    NeedsYouKind, PrLink, ReviewHold, RunState, RunningIssue, Step, Talk,
};
use crate::picker::{self, Base, Busy, Choice, Groups, LastSteps, issue_ref, open_pr, pr_link};
use crate::plugin;
use crate::runner::{
    self, End, Inbox, KillSignal, KillSwitch, RunSpec, Runner, Said, StreamParser,
};
use crate::store::{self, NewStep, StepRecord, Store};
use crate::transcript;
use crate::worktree::{self, Prepared, Removal, Workspace};

/// A command from the owner, sent by the dashboard or the CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Run the pipeline on its queue, or take back a pause that has not come into effect yet.
    /// With `milestone`, queue that one first when it is not queued yet.
    Start { milestone: Option<String> },
    /// Let the running issues finish, then wait.
    Pause,
    /// With `issue`, kill that one's session now, put it in "needs you" and go on with the
    /// others; a session that only answers the owner just ends. Without, kill every running session and stop the pipeline.
    Stop { issue: Option<u64> },
    /// Put a milestone at the end of the queue.
    Queue { milestone: String },
    /// Take a milestone off the queue. An issue of it that runs finishes.
    Unqueue { milestone: String },
    /// Put a queued milestone at place `to`, 0 for the first.
    Move { milestone: String, to: usize },
    /// How many issues run at once.
    SetParallel { issues: u32 },
    /// Take an item off "needs you": the owner has dealt with it.
    Dismiss { issue: u64, kind: NeedsYouKind },
    /// The owner handed the issue back: what it needed them for is settled.
    HandedBack { issue: u64 },
    /// A session answers the owner, or shows in a terminal.
    Talk(Talk),
    /// That is over.
    TalkEnded { issue: u64 },
}

/// Why a command was not carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    /// The command does not fit the current state; the text says why.
    Rejected(String),
    /// The run log could not record the command's effect, so the state is unchanged.
    Storage(String),
    /// GitHub did not carry out the command's write.
    Github(String),
    /// The driver task has ended, so nothing can be carried out.
    DriverGone,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(reason) => f.write_str(reason),
            Self::Storage(error) => write!(f, "the run log failed: {error}"),
            Self::Github(error) => f.write_str(error),
            Self::DriverGone => f.write_str("the driver has stopped"),
        }
    }
}

impl std::error::Error for CommandError {}

fn rejected<T>(reason: impl Into<String>) -> Result<T, CommandError> {
    Err(CommandError::Rejected(reason.into()))
}

/// Applies one command to the state. On rejection the state is left unchanged.
pub fn apply(state: &mut DashboardState, command: Command) -> Result<(), CommandError> {
    match command {
        Command::Start { milestone } => {
            let milestone = milestone.as_deref().map(str::trim);
            if milestone == Some("") {
                return rejected("the milestone must not be empty");
            }
            let new = milestone.filter(|title| state.milestone(title).is_none());
            if state.run_state == RunState::Running && new.is_none() {
                return rejected(match milestone {
                    Some(title) => format!("already running, and {title} is in the queue"),
                    None => "already running".to_owned(),
                });
            }
            if let Some(title) = new {
                state.milestones.push(MilestoneState::new(title));
            }
            if state.milestones.is_empty() {
                return rejected("nothing is queued: name the milestone to start on");
            }
            state.needs_you.retain(|i| i.kind != NeedsYouKind::Paused);
            state.run_state = RunState::Running;
            Ok(())
        }
        Command::Queue { milestone } => {
            let title = milestone.trim();
            if title.is_empty() {
                return rejected("the milestone must not be empty");
            }
            if state.milestone(title).is_some() {
                return rejected(format!("{title} is in the queue already"));
            }
            state.milestones.push(MilestoneState::new(title));
            Ok(())
        }
        Command::Unqueue { milestone } => {
            let title = milestone.trim();
            if state.milestone(title).is_none() {
                return rejected(format!("{title} is not in the queue"));
            }
            state.milestones.retain(|m| m.title != title);
            // The flags GitHub decides are no longer read.
            state.needs_you.retain(|item| {
                item.kind != NeedsYouKind::Comment || item.issue.milestone.as_deref() != Some(title)
            });
            if state.milestones.is_empty() {
                state.run_state = if state.running.is_empty() {
                    RunState::Idle
                } else {
                    RunState::Pausing
                };
            }
            Ok(())
        }
        Command::Move { milestone, to } => {
            let title = milestone.trim();
            let Some(from) = state.milestones.iter().position(|m| m.title == title) else {
                return rejected(format!("{title} is not in the queue"));
            };
            let moved = state.milestones.remove(from);
            let to = to.min(state.milestones.len());
            state.milestones.insert(to, moved);
            Ok(())
        }
        Command::SetParallel { issues } => {
            if !(1..=MAX_PARALLEL).contains(&issues) {
                return rejected(format!("from 1 to {MAX_PARALLEL} issues can run at once"));
            }
            state.parallel = issues;
            Ok(())
        }
        Command::Pause => match state.run_state {
            RunState::Running => {
                state.run_state = RunState::Pausing;
                pause_when_done(state);
                Ok(())
            }
            other => rejected(format!("cannot pause while {}", state_word(other))),
        },
        Command::Stop { issue: Some(issue) } => {
            match state.talk(issue) {
                Some(talk) if talk.terminal => return rejected(in_terminal(issue)),
                // Its own task takes it off the state once the session has ended.
                Some(_) => return Ok(()),
                None => {}
            }
            let Some(index) = state.running.iter().position(|r| r.issue.number == issue) else {
                return rejected(format!("#{issue} no longer runs, so nothing was stopped"));
            };
            let running = state.running.remove(index);
            stopped(state, running.issue);
            pause_when_done(state);
            Ok(())
        }
        Command::Stop { issue: None } => match state.run_state {
            RunState::Running | RunState::Pausing => {
                for running in std::mem::take(&mut state.running) {
                    stopped(state, running.issue);
                }
                state.run_state = RunState::Stopped;
                Ok(())
            }
            other => rejected(format!("cannot stop while {}", state_word(other))),
        },
        Command::Dismiss { issue, kind } => {
            match kind {
                NeedsYouKind::Comment => {
                    return rejected("GitHub decides which comments are flagged");
                }
                // While it runs, the driver looks at the queued milestones' worktrees and would
                // flag it again.
                NeedsYouKind::WorktreeKept
                    if state.run_state == RunState::Running && in_groups(state, issue) =>
                {
                    return rejected("it goes away on its own once the worktree is gone");
                }
                _ => {}
            }
            let before = state.needs_you.len();
            state
                .needs_you
                .retain(|item| item.issue.number != issue || item.kind != kind);
            if state.needs_you.len() == before {
                return rejected(format!("#{issue} has no such item any more"));
            }
            Ok(())
        }
        Command::HandedBack { issue } => {
            settle(state, issue);
            Ok(())
        }
        Command::Talk(talk) => {
            state.talks.retain(|other| other.issue != talk.issue);
            state.talks.push(talk);
            Ok(())
        }
        Command::TalkEnded { issue } => {
            state.talks.retain(|talk| talk.issue != issue);
            Ok(())
        }
    }
}

fn in_terminal(issue: u64) -> String {
    format!("the session of #{issue} is open in a terminal on the PC: close that window first")
}

/// Why no message reaches the running issue right now.
fn no_listener(running: &RunningIssue) -> String {
    let number = running.issue.number;
    if running.waiting_for_limit_until.is_some() {
        format!("the session of #{number} waits for the usage limit: write to it after that")
    } else if running.step == Step::Ci && running.transcript.is_none() {
        format!("#{number} waits for CI and no session works on it: stop it to talk to its session")
    } else {
        format!("the session of #{number} is just starting or ending: send it again in a moment")
    }
}

fn state_word(state: RunState) -> &'static str {
    match state {
        RunState::Idle => "nothing is started",
        RunState::Running => "running",
        RunState::Pausing => "pausing",
        RunState::Paused => "paused",
        RunState::Stopped => "stopped",
    }
}

/// Puts an issue the owner stopped in "needs you".
fn stopped(state: &mut DashboardState, issue: IssueRef) {
    returnable(state, &issue);
    flag_once(
        state,
        NeedsYouItem {
            issue,
            kind: NeedsYouKind::Stopped,
            reason: STOPPED_BY_OWNER.to_owned(),
            question: None,
        },
    );
}

/// A pause comes into effect once nothing runs any more.
fn pause_when_done(state: &mut DashboardState) {
    if state.run_state == RunState::Pausing && state.running.is_empty() {
        state.run_state = if state.milestones.is_empty() {
            RunState::Idle
        } else {
            RunState::Paused
        };
    }
}

fn clear_holds(state: &mut DashboardState) {
    for milestone in &mut state.milestones {
        milestone.hold = None;
    }
}

/// Takes the driver's items about `issue` off "needs you": it runs again, or it is back in
/// the queue. A kept worktree still needs the owner, and flagged comments are GitHub's.
fn settle(state: &mut DashboardState, issue: u64) {
    state.needs_you.retain(|item| {
        item.issue.number != issue
            || matches!(
                item.kind,
                NeedsYouKind::Comment | NeedsYouKind::WorktreeKept
            )
    });
}

/// Whether `issue` is in a queued milestone, as far as the last read of GitHub says.
fn in_groups(state: &DashboardState, issue: u64) -> bool {
    state
        .milestones
        .iter()
        .any(|m| m.open_issues.contains(&issue) || m.done.iter().any(|done| done.number == issue))
}

/// Notes that the owner can hand `issue` back, before the next read of GitHub says so.
fn returnable(state: &mut DashboardState, issue: &IssueRef) {
    if let Some(milestone) = issue
        .milestone
        .as_deref()
        .and_then(|title| state.milestone_mut(title))
        && !milestone.hand_back.contains(&issue.number)
    {
        milestone.hand_back.push(issue.number);
    }
}

/// Why the driver could do nothing with `issue` if the owner handed it back now, as far as
/// the last read of GitHub says.
fn not_returnable(state: &DashboardState, issue: u64) -> Option<String> {
    let takes = |m: &MilestoneState| {
        m.hand_back.contains(&issue) || m.ready_next.iter().any(|other| other.number == issue)
    };
    if state.milestones.iter().any(takes) {
        return None;
    }
    if state.milestones.is_empty() {
        return Some("nothing is queued: add the issue's milestone first".to_owned());
    }
    let listed = |m: &MilestoneState| {
        let groups = [&m.waiting_for_merge, &m.blocked, &m.not_queued, &m.done];
        groups
            .into_iter()
            .flatten()
            .find(|other| {
                other.number == issue || other.pr.as_ref().is_some_and(|pr| pr.number == issue)
            })
            .cloned()
    };
    let open = |m: &&MilestoneState| m.open_issues.contains(&issue);
    if let Some(milestone) = state.milestones.iter().find(open) {
        let note = listed(milestone)
            .filter(|other| other.number == issue)
            .and_then(|other| other.note);
        return Some(match note {
            Some(note) => format!("afterhours cannot take #{issue}: {note}"),
            None => format!("afterhours never worked on #{issue}, so it has nothing to go on with"),
        });
    }
    if let Some(other) = state.milestones.iter().find_map(listed) {
        return Some(if other.number == issue {
            format!("#{issue} is closed")
        } else {
            format!(
                "#{issue} is the PR of issue #{0}: hand back #{0}",
                other.number
            )
        });
    }
    let unread: Vec<&str> = state
        .milestones
        .iter()
        .filter(|m| m.synced_at.is_none())
        .map(|m| m.title.as_str())
        .collect();
    Some(if unread.is_empty() {
        format!(
            "#{issue} is not an open issue of a queued milestone ({}): add its milestone first",
            state.queue().join(", ")
        )
    } else {
        format!(
            "{} has not been read from GitHub yet: try again in a moment",
            unread.join(", ")
        )
    })
}

/// One read of the queued milestones from GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    /// Each milestone's groups, or why its read failed.
    pub milestones: Vec<(String, Result<Groups, String>)>,
    /// When the read finished, in Unix seconds.
    pub at: u64,
    /// The driver's changes to GitHub that the read can have seen (see `Reads`).
    pub epoch: u64,
}

/// Publishes a read from GitHub. It replaces each milestone's groups and the "needs you"
/// items GitHub decides; the driver's own items stay until their issue closes or, for a
/// question, the owner removed `needs-design`. A running issue shows under Running now only.
///
/// A milestone that is no longer queued is dropped. One whose read failed keeps its last good
/// groups and gets `github_error`. Returns whether the state changed.
pub fn apply_read(state: &mut DashboardState, read: Read) -> bool {
    let mut changed = false;
    for (title, result) in read.milestones {
        let Some(milestone) = state.milestone_mut(&title) else {
            continue;
        };
        match result {
            Err(error) if milestone.github_error.as_ref() == Some(&error) => {}
            Err(error) => {
                milestone.github_error = Some(error);
                changed = true;
            }
            Ok(groups) => {
                apply_groups(state, &title, groups, read.at);
                changed = true;
            }
        }
    }
    changed
}

/// Puts a good read of milestone `title` into the state.
fn apply_groups(state: &mut DashboardState, title: &str, groups: Groups, at: u64) {
    let known: HashSet<u64> = [
        &groups.ready_next,
        &groups.waiting_for_merge,
        &groups.blocked,
        &groups.not_queued,
    ]
    .into_iter()
    .flatten()
    .map(|issue| issue.number)
    .collect();
    let closed: HashSet<u64> = groups.done.iter().map(|issue| issue.number).collect();
    state.needs_you.retain(|item| {
        let number = item.issue.number;
        match item.kind {
            NeedsYouKind::Comment => item.issue.milestone.as_deref() != Some(title),
            NeedsYouKind::WorktreeKept | NeedsYouKind::Paused => true,
            NeedsYouKind::Question => {
                !closed.contains(&number)
                    && (!known.contains(&number) || groups.asking.contains(&number))
            }
            NeedsYouKind::Stopped | NeedsYouKind::Failed | NeedsYouKind::MergeRefused => {
                !closed.contains(&number)
            }
        }
    });
    // It may have moved here from another milestone.
    for item in &mut state.needs_you {
        if known.contains(&item.issue.number) {
            item.issue.milestone = Some(title.to_owned());
        }
    }
    state.needs_you.extend(groups.needs_you);
    // One the driver already lists in "needs you" is not lost.
    let listed: HashSet<u64> = state.needs_you.iter().map(|i| i.issue.number).collect();
    let running: Vec<u64> = state.running.iter().map(|r| r.issue.number).collect();
    // The worker decides on a hold only while it picks issues.
    let paused = state.run_state != RunState::Running;
    let Some(milestone) = state.milestone_mut(title) else {
        return;
    };
    milestone.ready_next = groups.ready_next;
    milestone.waiting_for_merge = groups.waiting_for_merge;
    milestone.blocked = groups.blocked;
    milestone.done = groups.done;
    milestone.not_queued = groups.not_queued;
    milestone.open_issues = groups.open;
    milestone.hand_back = groups.hand_back;
    for number in running {
        leave_groups(milestone, number);
    }
    milestone
        .not_queued
        .retain(|issue| !listed.contains(&issue.number));
    if let Some(hold) = &milestone.hold
        && paused
        && milestone.waiting_for_merge.len() < hold.limit as usize
    {
        milestone.hold = None;
    }
    milestone.synced_at = Some(at);
    milestone.github_error = None;
}

/// Takes an issue out of the groups GitHub gives, because it runs.
fn leave_groups(milestone: &mut MilestoneState, number: u64) {
    for group in [
        &mut milestone.ready_next,
        &mut milestone.waiting_for_merge,
        &mut milestone.blocked,
        &mut milestone.done,
        &mut milestone.not_queued,
    ] {
        group.retain(|issue| issue.number != number);
    }
}

/// The part of `state` the run log keeps: everything but the "needs you" items GitHub
/// decides, which the next read brings back.
fn drivers_own(state: &DashboardState) -> DashboardState {
    let mut own = state.clone();
    own.needs_you
        .retain(|item| item.kind != NeedsYouKind::Comment);
    own
}

/// How the driver works: who the owner is, how often it reads GitHub, how long a step may
/// run and where sessions find their skills and write their transcripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverConfig {
    /// The owner's GitHub login.
    pub owner: String,
    /// Time between two reads of the queued milestones, and between two looks at CI.
    pub interval: Duration,
    /// The hard timeout of one session.
    pub step_timeout: Duration,
    /// The plugin every session loads with `--plugin-dir`.
    pub plugin_dir: PathBuf,
    /// The data directory; transcripts go to its `transcripts/`.
    pub data_dir: PathBuf,
    /// How long a PR may show no checks at all before the driver takes it that the project
    /// runs no CI on PRs, and how long an update-branch may take to show a new head.
    pub no_checks_grace: Duration,
    /// Labels whose issues never auto-merge.
    pub no_auto_merge_labels: Vec<String>,
    /// How the driver merges.
    pub merge_method: MergeMethod,
    /// The project's implement command, with `{issue}` for the issue's number.
    pub implement: String,
    /// With this many PRs of a milestone waiting for the owner, no new issue of it starts; 0
    /// means no limit.
    pub max_waiting_prs: u32,
}

/// Fix-ci sessions per issue before red CI ends it in "needs you".
pub const MAX_FIX_CI: u32 = 3;
/// Failures in a row that pause the pipeline.
pub const MAX_FAILURES_IN_A_ROW: u32 = 2;
/// Update-branch rounds per issue, for each issue that runs at the same time (every merge puts
/// the others behind): a PR still behind main after them goes to "needs you".
pub const MAX_UPDATES: u32 = 3;
/// Reads that may find GitHub undecided about whether a PR can merge before the gate's
/// answer (wait) stands.
const MAX_UNDECIDED_READS: u32 = 3;
/// Tries to add `needs-design` before an issue that stopped with a question counts as failed.
const LABEL_TRIES: u32 = 3;
/// The least wait before a session that hit the usage limit again right after its reset.
const LIMIT_AGAIN_SECONDS: u64 = 5 * 60;
/// How long the driver waits for a usage limit that reported no reset time.
const LIMIT_RETRY_SECONDS: u64 = 30 * 60;
/// The prompt that resumes a session after a usage limit reset.
pub const LIMIT_RESET_PROMPT: &str =
    "The usage limit has reset. Carry on with your task where you left off.";
/// The prompt that resumes a session after the driver or the PC died.
pub const INTERRUPTED_PROMPT: &str = "This session was interrupted: the afterhours driver \
     restarted. Check the worktree's and the PR's state, and read the owner's newest comments on \
     the issue and the PR, then carry on with your task where you left off.";

/// The prompt that resumes the session of an issue the owner stopped and handed back.
pub const STOPPED_PROMPT: &str = "The owner stopped this session and has now handed the issue \
     back to you. Read what they changed or commented since, on the issue and on its PR if \
     there is one. Check the worktree's state, then carry on with your task where you left off.";
/// The prompt that resumes the session of an issue that stopped with a question.
pub const ANSWERED_PROMPT: &str = "The owner has handed the issue back after your question. Read \
     the issue's body, labels and the owner's comments again for the answer, and check the \
     worktree's state and whether its base branch moved on. Then claim the issue again and carry \
     on with your task. If the answer leaves something open, stop with a new question.";
/// Added to the review prompt when the owner handed back a PR that was waiting for them.
pub const HANDED_BACK_NOTE: &str = "The owner handed this PR back: first do what their \
     unresolved review threads and their PR comments ask, then review.";
/// Added to the fix-ci prompt when the owner handed back an issue whose CI step failed.
pub const HANDED_BACK_FIX_NOTE: &str = "The owner handed this PR back after its CI step ended \
     without a fix: read their comments on the PR and the issue first, and follow them.";
/// Added to the fix-ci prompt when the PR conflicts with `main`.
pub const CONFLICT_NOTE: &str = "The PR conflicts with its base branch, because something else \
     merged first: resolve that as the section on conflicts says. Its checks may be green.";
/// Resumes an implement session the owner talked to and handed back.
pub const TALKED_PROMPT: &str = "The owner talked with you here and has now handed the issue \
     back to you. What they decided in this conversation is settled, but later sessions do not \
     see it. So claim the issue again, then note each decision that changes the task, unless you \
     noted it already, in one short comment on the issue that begins with `Decided with the \
     owner:`. Read the issue's body, its labels and the owner's newest comments again too: they \
     may have answered there. Check the worktree's state and whether its base branch moved on, \
     then carry on with your task where you left off. If something is still open, stop with a new \
     question.";
/// Added to the prompt of another step that goes on in a session the owner talked to.
pub const TALKED_NOTE: &str = "The owner talked with you here before they handed this back. What \
     they decided in this conversation is settled, but later sessions do not see it: do it, and \
     unless you noted it already, note it in one short comment, on the PR if there is an open one \
     and else on the issue, that begins with `Decided with the owner:`.";
/// Stands before what the owner wrote when they handed the issue back.
pub const MESSAGE_INTRO: &str = "The owner wrote you this on the dashboard. It is their answer and \
     decides what is open. Later sessions do not see it: if it changes the task, note it in one \
     short comment, on the PR if there is one and else on the issue, that begins with `Decided \
     with the owner:`. They write:";
/// Stands before what the owner writes to a session while it works.
pub const LIVE_INTRO: &str = "The owner follows this session on the dashboard and writes to you. \
     Answer in text here before you do anything else, not on GitHub, then go on with your task \
     with that in mind. If you have just stopped with a question and this answers it, claim the \
     issue again and remove `needs-design` first. Later sessions do not see this: if it changes \
     the task, note it in one short comment, on the PR if there is one and else on the issue, \
     that begins with `Decided with the owner:`. They write:";
/// Stands before what the owner writes to a session that does not work on its task.
pub const TALK_INTRO: &str = "The owner opened this session on the dashboard to talk to you, and \
     reads your answer here. Answer them here, not on GitHub, and do what they ask. Do not go on \
     with your task on your own: they press Continue when you should. They write:";
/// How a session's comment about what the owner told it begins. It asks nothing.
const DECIDED: &str = "Decided with the owner:";
/// How long a hand-back waits for a stopped issue's session to end.
const STOP_WAIT: Duration = Duration::from_secs(20);
/// The longest message to a session, in characters.
const MAX_REPLY: usize = 60_000;
/// What `claude --resume` answers for a session it no longer has.
const NO_CONVERSATION: &str = "No conversation found";

/// "Needs you" reasons the driver gives.
pub const STOPPED_BY_OWNER: &str = "stopped by the owner";
pub const STOPPED_WITH_QUESTION: &str = "stopped with a question: answer it on the dashboard, \
     or on the issue and remove needs-design there";
pub const PAUSED_AFTER_FAILURES: &str = "two failures in a row: the pipeline paused";
/// A step failed and the daemon ended before it could say why.
const FAILED_BEFORE_RESTART: &str = "a step failed right before afterhours restarted";
/// The start of the reason for a merged PR's worktree that the driver kept.
pub const WORKTREE_KEPT: &str = "worktree kept after the merge";

/// What the worker reports to the driver task while it takes an issue through its steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The worker takes an issue, whose run begins at `step`.
    IssueStarted {
        issue: IssueRef,
        step: Step,
        /// Unix seconds.
        at: u64,
        /// The API path of the worktree setup's output, when the run begins with it.
        transcript: Option<String>,
        /// It ran when the daemon ended. A pause lets it finish too.
        resumed: bool,
    },
    /// A step of a running issue started (or carries on after a usage limit reset).
    StepStarted {
        issue: IssueRef,
        step: Step,
        /// Unix seconds.
        at: u64,
        /// The API path of the step's transcript, when a session runs.
        transcript: Option<String>,
    },
    /// The step of a running issue waits for the usage limit to reset at `until` (Unix
    /// seconds).
    WaitingForLimit { issue: u64, until: u64 },
    /// The issue is finished, one way or the other.
    IssueEnded { issue: IssueRef, ending: Ending },
    /// The driver kept a merged PR's worktree, for `reason`.
    WorktreeKept { issue: IssueRef, reason: String },
    /// A merged PR's worktree is gone, whoever removed it.
    WorktreeGone { issue: u64 },
    /// GitHub refused a merge the gate let through, outside the issue's own run.
    MergeRefused { issue: IssueRef, reason: String },
    /// The milestones with an issue that could start but waits because too many PRs wait for
    /// the owner.
    Holds(Vec<(String, ReviewHold)>),
    /// The interrupted issues a restart was to go on with need no more work.
    NothingToResume,
}

/// How an issue ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// Its PR is open, reviewed and green (or the project has no CI).
    Done,
    /// The implement session stopped with a question for the owner, whose text the driver may
    /// have read. Not a failure.
    Stopped(Option<String>),
    /// Anything else; the reason goes to "needs you".
    Failed(String),
    /// The owner's Stop ended it.
    Killed,
}

/// Applies one event from the worker. `failures` counts the issues in a row that failed:
/// a green PR resets it, a stop with a question leaves it, and reaching
/// [`MAX_FAILURES_IN_A_ROW`] pauses the pipeline with a "needs you" item and starts the
/// count again.
pub fn apply_event(state: &mut DashboardState, failures: &mut u32, event: Event) {
    match event {
        Event::IssueStarted {
            issue,
            step,
            at,
            transcript,
            resumed,
        } => {
            // A pause or stop may have come while the worker read GitHub.
            // So may an order that takes its milestone off the queue or its place away. One
            // that ran before a restart keeps both.
            let queued = |state: &DashboardState| {
                let title = issue.milestone.as_deref().unwrap_or_default();
                state.milestone(title).is_some()
            };
            let accepted = match state.run_state {
                RunState::Running => {
                    resumed || (queued(state) && state.running.len() < state.parallel as usize)
                }
                RunState::Pausing => resumed,
                _ => false,
            };
            if accepted && !state.runs(issue.number) {
                settle(state, issue.number);
                for milestone in &mut state.milestones {
                    leave_groups(milestone, issue.number);
                    if issue.milestone.as_ref() == Some(&milestone.title) {
                        milestone.hold = None;
                    }
                }
                state.running.push(RunningIssue {
                    issue,
                    step,
                    step_started_at: at,
                    transcript,
                    waiting_for_limit_until: None,
                });
            }
        }
        Event::StepStarted {
            issue,
            step,
            at,
            transcript,
        } => {
            // After a Stop the worker may still report a step it is about to give up.
            if let Some(running) = running_mut(state, issue.number) {
                *running = RunningIssue {
                    issue,
                    step,
                    step_started_at: at,
                    transcript,
                    waiting_for_limit_until: None,
                };
            }
        }
        Event::WaitingForLimit { issue, until } => {
            if let Some(running) = running_mut(state, issue) {
                running.waiting_for_limit_until = Some(until);
            }
        }
        Event::WorktreeKept { issue, reason } => flag_once(
            state,
            NeedsYouItem {
                issue,
                kind: NeedsYouKind::WorktreeKept,
                reason: format!("{WORKTREE_KEPT}: {reason}"),
                question: None,
            },
        ),
        Event::WorktreeGone { issue } => state
            .needs_you
            .retain(|item| item.issue.number != issue || item.kind != NeedsYouKind::WorktreeKept),
        Event::MergeRefused { issue, reason } => flag_once(
            state,
            NeedsYouItem {
                issue,
                kind: NeedsYouKind::MergeRefused,
                reason,
                question: None,
            },
        ),
        Event::NothingToResume => pause_when_done(state),
        Event::Holds(holds) => {
            // Without the worker's picks, the last ones stay.
            if state.run_state == RunState::Running {
                clear_holds(state);
                for (title, hold) in holds {
                    if let Some(milestone) = state.milestone_mut(&title) {
                        milestone.hold = Some(hold);
                    }
                }
            }
        }
        Event::IssueEnded { mut issue, ending } => {
            let running = &mut state.running;
            if let Some(index) = running.iter().position(|r| r.issue.number == issue.number) {
                // It may have got its PR while it ran.
                issue.pr = running.remove(index).issue.pr.or(issue.pr);
            }
            returnable(state, &issue);
            match ending {
                Ending::Done => *failures = 0,
                Ending::Stopped(question) => flag_once(
                    state,
                    NeedsYouItem {
                        issue,
                        kind: NeedsYouKind::Question,
                        reason: STOPPED_WITH_QUESTION.to_owned(),
                        question,
                    },
                ),
                // Stop put the running issue in "needs you"; one killed before it showed as
                // running gets its item here.
                Ending::Killed => stopped(state, issue),
                Ending::Failed(reason) => {
                    flag_once(
                        state,
                        NeedsYouItem {
                            issue: issue.clone(),
                            kind: NeedsYouKind::Failed,
                            reason,
                            question: None,
                        },
                    );
                    // The pause these two caused is still open: the others only run out.
                    if state
                        .needs_you
                        .iter()
                        .any(|i| i.kind == NeedsYouKind::Paused)
                    {
                        pause_when_done(state);
                        return;
                    }
                    *failures += 1;
                    if *failures >= MAX_FAILURES_IN_A_ROW {
                        *failures = 0;
                        if matches!(state.run_state, RunState::Running | RunState::Pausing) {
                            // Issues that still run finish first.
                            state.run_state = RunState::Pausing;
                            flag_once(
                                state,
                                NeedsYouItem {
                                    issue,
                                    kind: NeedsYouKind::Paused,
                                    reason: PAUSED_AFTER_FAILURES.to_owned(),
                                    question: None,
                                },
                            );
                        }
                    }
                }
            }
            pause_when_done(state);
        }
    }
}

fn running_mut(state: &mut DashboardState, issue: u64) -> Option<&mut RunningIssue> {
    state.running.iter_mut().find(|r| r.issue.number == issue)
}

/// What the merge gate decides for an issue's PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeDecision {
    /// Every condition holds: the driver merges it.
    Merge,
    /// Every condition holds but the PR is behind its base: the driver updates the branch,
    /// and CI must pass again before the merge.
    UpdateBranch,
    /// Every condition holds but the PR conflicts with its base: a session resolves that, and
    /// CI must pass again before the merge.
    Conflict,
    /// Every condition holds as far as GitHub knows yet: ask again.
    Undecided,
    /// The PR waits for the owner, for this reason.
    Wait(String),
}

/// The merge gate: the driver merges `pr` only when the issue has `auto-merge` and none of
/// the `never` labels, no one but `owner` commented on the issue, `owner` opened the PR
/// (anyone can open one that closes the issue), it is open, not a draft, targets `main`,
/// has no unresolved review thread, CI is green on its head commit, and GitHub reports it
/// mergeable. A PR that lacks commits of `main` is updated first: by the driver's own
/// comparison, since GitHub reports it only when branch protection asks for it. One that
/// conflicts with `main` first gets a session that resolves it.
pub fn merge_gate(issue: &Issue, pr: &PullRequest, owner: &str, never: &[String]) -> MergeDecision {
    let wait = |reason: String| MergeDecision::Wait(reason);
    if !issue.has_label(picker::AUTO_MERGE) {
        return wait(format!("no {} label", picker::AUTO_MERGE));
    }
    if let Some(label) = never.iter().find(|label| issue.has_label(label)) {
        return wait(format!("labelled {label}, which never auto-merges"));
    }
    let others = picker::outside_commenters(issue, owner);
    if !others.is_empty() {
        return wait(format!("comment from {}", others.join(", ")));
    }
    if usize::try_from(issue.comment_count).unwrap_or(usize::MAX) > issue.comment_authors.len() {
        return wait("more comments than the driver reads".to_owned());
    }
    if !pr
        .author
        .as_deref()
        .is_some_and(|author| author.eq_ignore_ascii_case(owner))
    {
        return wait(format!(
            "the PR is by {}, not the owner",
            pr.author.as_deref().unwrap_or("a deleted account")
        ));
    }
    match pr.state {
        PrState::Open => {}
        PrState::Merged => return wait("the PR is merged".to_owned()),
        PrState::Closed => return wait("the PR is closed".to_owned()),
    }
    if pr.draft {
        return wait("the PR is a draft".to_owned());
    }
    if pr.base_branch != picker::MAIN {
        return wait(format!("stacked on {}", pr.base_branch));
    }
    match pr.unresolved_threads {
        0 => {}
        1 => return wait("1 unresolved review thread".to_owned()),
        n => return wait(format!("{n} unresolved review threads")),
    }
    // GitHub starts no checks on a PR that conflicts, so waiting for them would never end.
    if pr.merge_state == MergeState::Dirty && pr.ci == CiStatus::None {
        return MergeDecision::Conflict;
    }
    if pr.ci != CiStatus::Success {
        return wait("CI is not green on the head commit".to_owned());
    }
    match (pr.merge_state, pr.behind) {
        // Updating the branch would fail on these.
        (MergeState::Dirty, _) => MergeDecision::Conflict,
        (MergeState::Draft, _) => wait("the PR is a draft".to_owned()),
        (MergeState::Behind, _) | (_, Some(1..)) => MergeDecision::UpdateBranch,
        (MergeState::Blocked, _) => wait("GitHub blocks the merge (branch protection)".to_owned()),
        (MergeState::Unstable, _) => wait("GitHub reports failing checks".to_owned()),
        (MergeState::Unknown, _) | (_, None) => MergeDecision::Undecided,
        (MergeState::Clean | MergeState::HasHooks, Some(0)) => MergeDecision::Merge,
    }
}

/// Adds a "needs you" item. One of the same issue and kind with the same reason is only
/// brought up to date: the issue may have a new title or PR. A kept worktree and a refused
/// merge have one reason at a time, the newest.
fn flag_once(state: &mut DashboardState, item: NeedsYouItem) {
    let listed = state.needs_you.iter_mut().find(|listed| {
        listed.issue.number == item.issue.number
            && listed.kind == item.kind
            && (listed.reason == item.reason
                || matches!(
                    item.kind,
                    NeedsYouKind::WorktreeKept | NeedsYouKind::MergeRefused
                ))
    });
    match listed {
        Some(listed) => *listed = item,
        None => state.needs_you.push(item),
    }
}

/// The implement step's outcome as GitHub shows it after the session: an open PR that
/// closes the issue means done; the issue unassigned with more comments than
/// `comments_before`, or with `needs-design`, means stopped; neither means failed.
pub fn implement_outcome(comments_before: u32, after: &Issue) -> store::Outcome {
    if open_pr(after).is_some() {
        store::Outcome::Done
    } else if after.assignees.is_empty()
        && (after.comment_count > comments_before || after.has_label(picker::NEEDS_DESIGN))
    {
        store::Outcome::Stopped
    } else {
        store::Outcome::Failed
    }
}

/// What the driver saw while it waited for CI on the PR's head commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiWait {
    Green,
    Red {
        head: String,
    },
    /// No check reported within [`DriverConfig::no_checks_grace`].
    NoChecks,
    /// After an update-branch, the PR's head did not move within
    /// [`DriverConfig::no_checks_grace`].
    Stale,
    Merged,
    Closed,
    Killed,
}

/// What follows a CI wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiNext {
    Done,
    /// Start fix-ci attempt `attempt`; `head` is the commit whose checks failed.
    Fix {
        head: String,
    },
    Fail(String),
    Killed,
}

/// The CI rule: green (or no CI at all) is done; red starts a fix-ci session until
/// [`MAX_FIX_CI`] attempts were made, then fails. `waits` counts the CI waits of this round
/// so far, this one included.
pub fn ci_next(wait: CiWait, waits: u32) -> CiNext {
    match wait {
        CiWait::Green | CiWait::NoChecks | CiWait::Merged => CiNext::Done,
        CiWait::Red { .. } if waits > MAX_FIX_CI => CiNext::Fail(format!(
            "CI is still red after {MAX_FIX_CI} fix-ci attempts"
        )),
        CiWait::Red { head } => CiNext::Fix { head },
        CiWait::Closed => CiNext::Fail("the PR was closed".to_owned()),
        CiWait::Stale => CiNext::Fail("the update-branch did not move the PR's head".to_owned()),
        CiWait::Killed => CiNext::Killed,
    }
}

/// Which CI wait of its round step `id` is, counted from the run log (`steps`, oldest
/// first): the CI steps right before it that ended done, each with its fix-ci session,
/// belong to the same round. So a restart gives no new fix-ci sessions, but an issue handed
/// back after its CI failed or was stopped gets a full round.
pub fn ci_waits(steps: &[StepRecord], id: i64) -> u32 {
    let before = steps
        .iter()
        .rev()
        .skip_while(|step| step.id != id)
        .skip(1)
        .take_while(|step| {
            step.step == Step::Ci
                && step.outcome == Some(store::Outcome::Done)
                && step.session_id.is_some()
        })
        .count();
    u32::try_from(before).unwrap_or(u32::MAX - 1) + 1
}

/// The implement prompt: the project's implement command with the issue's number, then the
/// worktree and the base the driver branched from.
pub fn implement_prompt(command: &str, number: u64, branch: &str, base: Option<&Base>) -> String {
    let mut prompt = command.replace(ISSUE_PLACEHOLDER, &number.to_string());
    prompt.push_str("\n\n");
    match base {
        Some(base) => {
            let _ = write!(
                prompt,
                "The afterhours driver created this worktree on branch `{branch}` from \
                 `origin/{}`. Open the PR against `{}`.",
                base.branch(),
                base.branch()
            );
        }
        None => {
            let _ = write!(
                prompt,
                "The afterhours driver created this worktree on branch `{branch}`."
            );
        }
    }
    prompt
}

fn step_slug(step: Step) -> &'static str {
    match step {
        Step::Implement => "implement",
        Step::Review => "review",
        Step::Ci => "ci",
    }
}

/// The API path that serves a step's transcript (see `api.rs`).
pub fn transcript_url(issue: u64, step: Step, attempt: u32) -> String {
    format!(
        "/api/transcripts/{issue}/{}-{attempt}.jsonl",
        step_slug(step)
    )
}

type Request = (Command, oneshot::Sender<Result<(), CommandError>>);
/// An event with the driver task's answer once the state shows it.
type Report = (Event, oneshot::Sender<()>);
type SharedStore = Arc<Mutex<Store>>;
type KillSlots = Arc<Mutex<Kills>>;
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where the driver task finds the switches a Stop or Pause has to pull.
#[derive(Default)]
struct Kills {
    /// Ends the worker's pass between issues before its next write.
    pass: Option<KillSwitch>,
    /// By issue: ends its run.
    issues: HashMap<u64, KillSwitch>,
    /// By issue: ends the session that answers the owner.
    talks: HashMap<u64, KillSwitch>,
}

/// What the API asks of GitHub on the owner's behalf, for a [`Handle`] that does not name
/// the [`Github`] it was built with.
trait Remote: Send + Sync {
    fn milestones(&self) -> BoxFuture<'_, anyhow::Result<Vec<MilestoneInfo>>>;
    /// Removes `needs-design`, then the owner's assignment, which makes the issue pickable.
    fn hand_back<'a>(&'a self, issue: u64, owner: &'a str) -> BoxFuture<'a, anyhow::Result<()>>;
}

/// The sessions the owner talks to, for a [`Handle`] that does not name the [`Runner`] it was
/// built with.
trait Sessions: Send + Sync {
    fn resume<'a>(
        &'a self,
        session_id: &'a str,
        spec: RunSpec,
    ) -> BoxFuture<'a, anyhow::Result<runner::Outcome>>;
    fn can_resume_in(&self, cwd: &Path) -> anyhow::Result<()>;
    fn open_terminal<'a>(
        &'a self,
        session_id: &'a str,
        cwd: &'a Path,
        plugin_dir: &'a Path,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
}

impl<R: Runner> Sessions for R {
    fn resume<'a>(
        &'a self,
        session_id: &'a str,
        spec: RunSpec,
    ) -> BoxFuture<'a, anyhow::Result<runner::Outcome>> {
        Box::pin(Runner::resume(self, session_id, spec))
    }

    fn can_resume_in(&self, cwd: &Path) -> anyhow::Result<()> {
        Runner::can_resume_in(self, cwd)
    }

    fn open_terminal<'a>(
        &'a self,
        session_id: &'a str,
        cwd: &'a Path,
        plugin_dir: &'a Path,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(Runner::open_terminal(self, session_id, cwd, plugin_dir))
    }
}

impl<G: Github> Remote for G {
    fn milestones(&self) -> BoxFuture<'_, anyhow::Result<Vec<MilestoneInfo>>> {
        Box::pin(Github::milestones(self))
    }

    fn hand_back<'a>(&'a self, issue: u64, owner: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.remove_label(issue, picker::NEEDS_DESIGN).await?;
            self.unassign(issue, owner).await
        })
    }
}

/// How the driver, its poller and its worker tell each other about reads of GitHub.
#[derive(Debug)]
struct Reads {
    /// Wakes the poller for a read right away.
    refresh: Notify,
    /// Counts the times the driver changed GitHub. A read that began before the newest
    /// change is out of date and dropped.
    epoch: AtomicU64,
    /// Counts the reads that arrived; the idle worker waits for the next.
    arrived: watch::Sender<u64>,
    /// The issues the worker is on, by number, until all it does about their end is done:
    /// after a Stop that is later than the state says.
    busy: watch::Sender<BTreeMap<u64, Busy>>,
    /// The interrupted issues a restart still has to go on with. A pause waits for them too.
    interrupted: AtomicUsize,
    /// The issues whose refused merge the worker tries again, because the owner dismissed it.
    retry_merge: Mutex<HashSet<u64>>,
    /// The issues the owner is handing back right now. The worker takes none of them before
    /// GitHub and the run log have all of it.
    handing_back: Mutex<HashSet<u64>>,
    /// The replies whose hand-back failed, by issue: their ids in the run log. The issue may
    /// have gone back all the same; else the owner's next hand-back replaces them.
    unsent: Mutex<HashMap<u64, i64>>,
    /// The ways to the sessions that run now, by issue.
    lines: Mutex<HashMap<u64, Listener>>,
}

/// A session that takes the owner's messages.
#[derive(Debug)]
struct Listener {
    inbox: Inbox,
    /// Stands before every message.
    intro: &'static str,
    /// The row of its step, for one that works on its issue.
    row: Option<i64>,
}

/// A session takes the owner's messages until this is dropped.
struct Line<'a> {
    reads: &'a Reads,
    issue: u64,
}

impl Drop for Line<'_> {
    fn drop(&mut self) {
        let mut lines = self.reads.lines.lock().expect("lock poisoned");
        lines.remove(&self.issue);
    }
}

/// The owner talks to the issue's session: the worker stays off it until this is dropped.
struct Talking {
    reads: Arc<Reads>,
    issue: u64,
}

impl Drop for Talking {
    fn drop(&mut self) {
        self.reads.busy.send_modify(|on| {
            on.remove(&self.issue);
        });
    }
}

/// Keeps the worker off an issue until it is dropped.
struct HandingBack {
    reads: Arc<Reads>,
    issue: u64,
}

impl Drop for HandingBack {
    fn drop(&mut self) {
        let mut handing_back = self.reads.handing_back.lock().expect("lock poisoned");
        handing_back.remove(&self.issue);
    }
}

impl Default for Reads {
    fn default() -> Self {
        Self {
            refresh: Notify::new(),
            epoch: AtomicU64::new(0),
            arrived: watch::channel(0).0,
            busy: watch::channel(BTreeMap::new()).0,
            interrupted: AtomicUsize::new(0),
            retry_merge: Mutex::default(),
            handing_back: Mutex::default(),
            unsent: Mutex::default(),
            lines: Mutex::default(),
        }
    }
}

impl Reads {
    /// GitHub changed: reads under way no longer count, and a new one starts now.
    fn outdated(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.refresh.notify_one();
    }

    /// Notes that the worker takes this issue. `false` while the owner hands it back or talks
    /// to its session.
    fn take(&self, issue: Busy) -> bool {
        let handing_back = self.handing_back.lock().expect("lock poisoned");
        let free = !handing_back.contains(&issue.number)
            && !self.busy.borrow().contains_key(&issue.number);
        if free {
            self.busy.send_modify(|on| {
                on.insert(issue.number, issue);
            });
        }
        free
    }

    /// Keeps the worker off `issue`. `None` when it is on it, or when another hand-back is
    /// under way.
    fn hold_back(self: &Arc<Self>, issue: u64) -> Option<HandingBack> {
        let mut handing_back = self.handing_back.lock().expect("lock poisoned");
        let free = !self.busy.borrow().contains_key(&issue) && handing_back.insert(issue);
        free.then(|| HandingBack {
            reads: Arc::clone(self),
            issue,
        })
    }

    /// Keeps the worker off `issue` while the owner talks to its session. `None` when the
    /// worker is on it or it is being handed back.
    fn talk(self: &Arc<Self>, issue: u64) -> Option<Talking> {
        // It takes no place of the milestone's.
        let talking = Busy {
            number: issue,
            milestone: None,
            auto_merge: false,
            merging: false,
            talking: true,
        };
        self.take(talking).then(|| Talking {
            reads: Arc::clone(self),
            issue,
        })
    }

    /// Lets the owner write to the issue's session.
    fn listen(&self, issue: u64, listener: Listener) -> Line<'_> {
        let mut lines = self.lines.lock().expect("lock poisoned");
        lines.insert(issue, listener);
        Line { reads: self, issue }
    }

    /// The step row of the session that works on `issue` and takes messages.
    fn row_of(&self, issue: u64) -> Option<i64> {
        let lines = self.lines.lock().expect("lock poisoned");
        lines.get(&issue)?.row
    }

    /// Gives the owner's words to the session that runs for `issue`, if one takes them.
    fn tell(&self, issue: u64, words: &str) -> bool {
        let lines = self.lines.lock().expect("lock poisoned");
        lines.get(&issue).is_some_and(|to| {
            to.inbox.send(Said {
                words: words.to_owned(),
                prompt: format!("{}\n\n{words}", to.intro),
            })
        })
    }

    /// The issues the worker is on, and those whose sessions the owner talks to.
    fn busy(&self) -> Vec<Busy> {
        self.busy.borrow().values().cloned().collect()
    }
}

/// Runs `work` on the store off the async runtime.
async fn with_store<T: Send + 'static>(
    store: &SharedStore,
    work: impl FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let store = Arc::clone(store);
    task::spawn_blocking(move || work(&mut store.lock().expect("run log lock poisoned")))
        .await
        .expect("the run log panicked")
}

/// The way to reach the driver task: send commands, read or watch its state.
#[derive(Clone)]
pub struct Handle {
    commands: mpsc::Sender<Request>,
    state: watch::Receiver<DashboardState>,
    store: SharedStore,
    remote: Arc<dyn Remote>,
    sessions: Arc<dyn Sessions>,
    reads: Arc<Reads>,
    kills: KillSlots,
    config: DriverConfig,
}

impl Handle {
    /// The repository's open milestones.
    pub async fn milestones(&self) -> anyhow::Result<Vec<MilestoneInfo>> {
        self.remote.milestones().await
    }

    /// Reads the queued milestones from GitHub now instead of at the next interval.
    pub fn refresh(&self) {
        self.reads.refresh.notify_one();
    }

    /// Gives an issue back to the driver: removes `needs-design` and the owner's assignment
    /// on GitHub, and clears what the issue needed the owner for.
    pub async fn hand_back(&self, issue: u64) -> Result<(), CommandError> {
        self.to_the_end(move |handle| async move {
            let _held = handle.hold_back(issue).await?;
            handle.forget_unsent(issue).await?;
            handle.give_back(issue).await
        })
        .await
    }

    /// Hands an issue back with the owner's message for its next session. It does not go on
    /// GitHub: the session notes there what it decides.
    pub async fn reply(&self, issue: u64, text: &str) -> Result<(), CommandError> {
        let text = message(text)?;
        self.to_the_end(move |handle| async move {
            let _held = handle.hold_back(issue).await?;
            handle.forget_unsent(issue).await?;
            // Before GitHub: once the issue is handed back, it may start.
            let id = handle
                .stored(move |store| store.add_message(issue, &text))
                .await?;
            let given = handle.give_back(issue).await;
            if let (Err(CommandError::Github(_)), Some(id)) = (&given, id) {
                let mut unsent = handle.reads.unsent.lock().expect("lock poisoned");
                unsent.insert(issue, id);
            }
            given
        })
        .await
    }

    /// Drops the reply whose hand-back failed: the owner hands the issue back anew, maybe in
    /// other words.
    async fn forget_unsent(&self, issue: u64) -> Result<(), CommandError> {
        let unsent = {
            let mut unsent = self.reads.unsent.lock().expect("lock poisoned");
            unsent.remove(&issue)
        };
        match unsent {
            Some(id) => self.stored(move |store| store.drop_message(id)).await,
            None => Ok(()),
        }
    }

    /// Runs `work` on the run log for a command.
    async fn stored<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
    ) -> Result<T, CommandError> {
        with_store(&self.store, work)
            .await
            .map_err(|error| CommandError::Storage(format!("{error:#}")))
    }

    /// Gives the owner's words to the issue's session. One that works on its issue reads them
    /// at its next step. Any other answers them now and nothing else: the issue goes on when
    /// the owner hands it back. The answer is in the session's transcript.
    pub async fn talk(&self, issue: u64, text: &str) -> Result<(), CommandError> {
        let text = message(text)?;
        self.to_the_end(move |handle| async move {
            // First in the run log: a session that is cut off before it reads this does not
            // take it along.
            let kept = match handle.reads.row_of(issue) {
                Some(row) => {
                    let text = text.clone();
                    let add = move |store: &mut Store| store.add_told(issue, row, &text);
                    Some(handle.stored(add).await?)
                }
                None => None,
            };
            if handle.reads.tell(issue, &text) {
                return Ok(());
            }
            if let Some(id) = kept {
                handle.stored(move |store| store.drop_told(id)).await?;
            }
            handle.open_talk(issue, Some(text)).await
        })
        .await
    }

    /// Opens the issue's session in a terminal window on this PC. The issue does not go on
    /// before the window is closed.
    pub async fn open_terminal(&self, issue: u64) -> Result<(), CommandError> {
        self.to_the_end(move |handle| async move { handle.open_talk(issue, None).await })
            .await
    }

    /// Resumes the issue's newest session with the owner's words, or in a terminal without.
    async fn open_talk(&self, issue: u64, words: Option<String>) -> Result<(), CommandError> {
        let state = self.state();
        if let Some(running) = state.running.iter().find(|r| r.issue.number == issue) {
            return rejected(match words {
                Some(_) => no_listener(running),
                None => format!("#{issue} is running: stop it first"),
            });
        }
        self.until_free(issue, &state).await?;
        let Some(talking) = self.reads.talk(issue) else {
            return rejected(format!("#{issue} is just going on: try again in a moment"));
        };
        let (steps, running) = self
            .stored(move |store| Ok((store.steps_for_issue(issue)?, store.running()?)))
            .await?;
        if running.iter().any(|(number, _)| *number == issue) {
            return rejected(format!(
                "a restart interrupted #{issue}: it goes on by itself once the pipeline runs \
                 and GitHub answers. Write to it then"
            ));
        }
        let Some((step, session_id)) = steps.iter().rev().find_map(|step| {
            let session_id = session_id_of(&self.config.data_dir, step)?;
            Some((step, session_id))
        }) else {
            return rejected(format!("no session has worked on #{issue} yet"));
        };
        let Some(worktree) = step.worktree.clone() else {
            return rejected(format!("the worktree of #{issue} is not known"));
        };
        if let Err(error) = self.sessions.can_resume_in(&worktree) {
            return rejected(format!("the session of #{issue} cannot go on: {error:#}"));
        }
        let id = session_id.clone();
        self.stored(move |store| store.set_talked_to(issue, &id))
            .await?;

        let transcript = transcript_of(&self.config.data_dir, step);
        self.send(Command::Talk(Talk {
            issue,
            transcript: transcript_url(issue, step.step, step.attempt),
            since: now_unix(),
            terminal: words.is_none(),
        }))
        .await?;
        let handle = self.clone();
        tokio::spawn(async move {
            let ended = match words {
                Some(words) => {
                    let end = handle.answer(issue, &session_id, words, worktree, &transcript);
                    end.await
                }
                None => {
                    let config = &handle.config;
                    note(&transcript, "opened in a terminal on the PC").await;
                    let window =
                        handle
                            .sessions
                            .open_terminal(&session_id, &worktree, &config.plugin_dir);
                    Some(match window.await {
                        Ok(()) => "the terminal is closed".to_owned(),
                        Err(error) => format!("{error:#}"),
                    })
                }
            };
            if let Some(text) = ended {
                note(&transcript, &text).await;
            }
            // Fails only when the daemon ends.
            let _ = handle.send(Command::TalkEnded { issue }).await;
            drop(talking);
            // The session may have pushed or commented.
            handle.reads.outdated();
        });
        Ok(())
    }

    /// Runs one turn of a session that answers the owner. Returns what the owner has to know
    /// when it did not end by itself.
    async fn answer(
        &self,
        issue: u64,
        session_id: &str,
        words: String,
        worktree: PathBuf,
        transcript: &Path,
    ) -> Option<String> {
        let switch = KillSwitch::default();
        let kill = switch.signal();
        let talks = |change: &mut dyn FnMut(&mut HashMap<u64, KillSwitch>)| {
            change(&mut self.kills.lock().expect("kill lock poisoned").talks);
        };
        talks(&mut |talks| {
            talks.insert(issue, switch.clone());
        });
        let inbox = Inbox::default();
        let listener = Listener {
            inbox: inbox.clone(),
            intro: TALK_INTRO,
            row: None,
        };
        let line = self.reads.listen(issue, listener);
        let spec = RunSpec {
            cwd: worktree,
            prompt: format!("{TALK_INTRO}\n\n{words}"),
            says: vec![words],
            inbox,
            plugin_dir: self.config.plugin_dir.clone(),
            transcript: transcript.to_owned(),
            timeout: self.config.step_timeout,
            kill,
        };
        let outcome = self.sessions.resume(session_id, spec).await;
        drop(line);
        talks(&mut |talks| {
            talks.remove(&issue);
        });
        match outcome {
            Ok(outcome) => talk_note(&outcome.end, now_unix()),
            Err(error) => Some(format!("the session did not start: {error:#}")),
        }
    }

    /// Runs `work` in a task of its own: a phone that loses its connection must not leave a
    /// message half sent.
    async fn to_the_end<F>(
        &self,
        work: impl FnOnce(Self) -> F + Send + 'static,
    ) -> Result<(), CommandError>
    where
        F: Future<Output = Result<(), CommandError>> + Send + 'static,
    {
        let task = tokio::spawn(work(self.clone()));
        task.await.map_err(|_| CommandError::DriverGone)?
    }

    /// Keeps the worker off an issue for its hand-back. Rejects one that still runs or that
    /// the driver could do nothing with.
    async fn hold_back(&self, issue: u64) -> Result<HandingBack, CommandError> {
        let state = self.state();
        if state.runs(issue) {
            return rejected(format!("#{issue} is running"));
        }
        self.until_free(issue, &state).await?;
        let Some(held) = self.reads.hold_back(issue) else {
            return rejected(format!("#{issue} is being handed back already"));
        };
        match not_returnable(&self.state(), issue) {
            Some(reason) => rejected(reason),
            None => Ok(held),
        }
    }

    /// Waits until nothing works on an issue that does not run. Rejects one whose session is
    /// with the owner.
    async fn until_free(&self, issue: u64, state: &DashboardState) -> Result<(), CommandError> {
        match state.talk(issue) {
            Some(talk) if talk.terminal => return rejected(in_terminal(issue)),
            Some(_) => {
                return rejected(format!(
                    "the session of #{issue} still answers you: wait until it is done, or stop it"
                ));
            }
            None => {}
        }
        // Right after a Stop the worker still ends the session and keeps the issue assigned.
        let mut busy = self.reads.busy.subscribe();
        let ended = async { busy.wait_for(|on| !on.contains_key(&issue)).await.is_ok() };
        if tokio::time::timeout(STOP_WAIT, ended).await.is_err() {
            return rejected(format!("#{issue} is still stopping: try again in a moment"));
        }
        Ok(())
    }

    async fn give_back(&self, issue: u64) -> Result<(), CommandError> {
        self.remote
            .hand_back(issue, &self.config.owner)
            .await
            .map_err(|error| CommandError::Github(format!("{error:#}")))?;
        // One that a restart was to go on with starts from what the owner says now.
        with_store(&self.store, move |store| store.set_ended(issue))
            .await
            .map_err(|error| CommandError::Storage(format!("{error:#}")))?;
        self.reads.outdated();
        self.send(Command::HandedBack { issue }).await
    }

    /// Sends a command and waits until the driver has applied or rejected it.
    pub async fn send(&self, command: Command) -> Result<(), CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send((command, reply_tx))
            .await
            .map_err(|_| CommandError::DriverGone)?;
        reply_rx.await.map_err(|_| CommandError::DriverGone)?
    }

    /// The current state.
    pub fn state(&self) -> DashboardState {
        self.state.borrow().clone()
    }

    /// A receiver that sees every state change.
    pub fn subscribe(&self) -> watch::Receiver<DashboardState> {
        self.state.clone()
    }

    /// The newest `limit` steps from the run log, of one issue or of all, newest first.
    pub async fn recent_steps(
        &self,
        issue: Option<u64>,
        limit: u32,
    ) -> anyhow::Result<Vec<StepRecord>> {
        with_store(&self.store, move |store| store.recent_steps(issue, limit)).await
    }
}

/// The owner's messages as the end of a prompt.
fn with_intro(messages: &[String]) -> String {
    if messages.is_empty() {
        return String::new();
    }
    format!("\n\n{MESSAGE_INTRO}\n\n{}", messages.join("\n\n"))
}

/// The owner's text without the space around it, when a session can take it.
fn message(text: &str) -> Result<String, CommandError> {
    let text = text.trim();
    if text.is_empty() {
        return rejected("the message is empty");
    }
    if text.chars().count() > MAX_REPLY {
        return rejected(format!(
            "the message is too long: a session takes {MAX_REPLY} characters at most"
        ));
    }
    Ok(text.to_owned())
}

/// What the owner has to know about the end of a session that answered them.
fn talk_note(end: &End, now: u64) -> Option<String> {
    Some(match end {
        End::Completed { .. } => return None,
        End::Killed => "stopped by you".to_owned(),
        End::TimedOut => "stopped: it ran past the step timeout".to_owned(),
        End::UsageLimit { resets_at } => match resets_at.and_then(|at| at.checked_sub(now)) {
            Some(left) => format!(
                "the usage limit is reached: write again in {} min",
                left / 60 + 1
            ),
            None => "the usage limit is reached: write again later".to_owned(),
        },
        End::Failed { error, .. } if error.contains(NO_CONVERSATION) => {
            "claude no longer has this session: Continue starts a new one".to_owned()
        }
        End::Failed { error, .. } => format!("the session failed: {error}"),
    })
}

/// Writes a line about the talk into its transcript.
async fn note(transcript: &Path, text: &str) {
    if let Err(error) = transcript::append(transcript, transcript::NOTE, text).await {
        tracing::warn!("cannot write to {}: {error}", transcript.display());
    }
}

/// What the driver loads from the run log at startup.
struct Loaded {
    state: DashboardState,
    failures: u32,
    /// The steps a restart goes on from, one per issue.
    resume: Vec<Interrupted>,
    /// Issues that were ending when the daemon ended.
    ending: Vec<Unended>,
}

/// An issue whose run had ended when the daemon did, but not all that follows from it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unended {
    issue: u64,
    milestone: String,
    /// How it ended, when the owner does not know yet.
    ending: Option<Ending>,
}

/// An issue that ran when the daemon ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Interrupted {
    /// Its last step in the run log.
    step: StepRecord,
    /// The milestone it was taken from, which may be off the queue since.
    milestone: String,
}

/// The step a restart goes on from, for an issue that ran when the daemon died: its `newest`
/// one in the run log, unless the issue had ended. It is unfinished, or it was done and the
/// issue's next step had not started. While the pipeline is paused or stopped, it waits for
/// the next Start.
fn to_resume(state: &DashboardState, newest: Option<StepRecord>) -> Option<StepRecord> {
    let step = newest?;
    let ended = state.needs_you.iter().any(|item| {
        item.issue.number == step.issue
            && matches!(
                item.kind,
                NeedsYouKind::Question | NeedsYouKind::Stopped | NeedsYouKind::Failed
            )
    });
    let goes_on = match step.outcome {
        None => true,
        // Green CI ends the issue; a CI step with a session pushed a fix, and CI runs again.
        Some(store::Outcome::Done) => step.step != Step::Ci || step.session_id.is_some(),
        Some(_) => false,
    };
    (state.run_state != RunState::Idle && !ended && goes_on).then_some(step)
}

/// The issues a restart goes on with, the one that started first on top, and those that were
/// ending: stopped or failed, and maybe not assigned yet. The run log forgets the others.
fn interrupted(
    store: &mut Store,
    state: &DashboardState,
) -> anyhow::Result<(Vec<Interrupted>, Vec<Unended>)> {
    let mut last = store.last_steps()?;
    let mut resume = Vec::new();
    let mut ending = Vec::new();
    for (issue, milestone) in store.running()? {
        let last = last.remove(&issue);
        if let Some(step) = to_resume(state, last.clone()) {
            resume.push(Interrupted { step, milestone });
            continue;
        }
        let told = |kind| {
            let mut items = state.needs_you.iter();
            items.any(|item| item.issue.number == issue && item.kind == kind)
        };
        let outcome = last.as_ref().and_then(|step| step.outcome);
        let stopped = told(NeedsYouKind::Stopped);
        let known = stopped || told(NeedsYouKind::Failed) || told(NeedsYouKind::Question);
        match (&last, outcome) {
            (Some(step), None) => {
                store.end_step(step.id, now_unix(), store::Outcome::Killed)?;
            }
            // The Stop came between two steps. The run log has to say so, or the PR could
            // merge.
            (_, None | Some(store::Outcome::Done)) if stopped => {
                let row = store.start_step(&NewStep {
                    issue,
                    step: Step::Ci,
                    attempt: store.next_attempt(issue, Step::Ci)?,
                    session_id: None,
                    worktree: last.as_ref().and_then(|step| step.worktree.clone()),
                    branch: last.as_ref().and_then(|step| step.branch.clone()),
                    started_at: now_unix(),
                })?;
                store.end_step(row, now_unix(), store::Outcome::Killed)?;
            }
            (_, Some(store::Outcome::Killed | store::Outcome::Failed)) => {}
            (_, Some(store::Outcome::Stopped)) if !known => {}
            _ => {
                store.set_ended(issue)?;
                continue;
            }
        }
        let how = match outcome {
            Some(store::Outcome::Stopped) => Ending::Stopped(None),
            Some(store::Outcome::Failed) => Ending::Failed(FAILED_BEFORE_RESTART.to_owned()),
            _ => Ending::Killed,
        };
        ending.push(Unended {
            issue,
            milestone,
            ending: (!known).then_some(how),
        });
    }
    resume.sort_by_key(|interrupted| interrupted.step.id);
    Ok((resume, ending))
}

/// Loads the state from the run log and starts the driver on it (see [`spawn`]). The issues
/// the run log shows unfinished while the pipeline was running go on.
pub async fn start<G: Github, R: Runner, W: Workspace>(
    store: Store,
    github: Arc<G>,
    runner: Arc<R>,
    workspace: Arc<W>,
    config: DriverConfig,
) -> anyhow::Result<Handle> {
    let mut store = store;
    let (store, loaded) = task::spawn_blocking(move || {
        let mut state = store.load_state()?;
        let failures = store.load_run()?.consecutive_failures;
        let (resume, ending) = interrupted(&mut store, &state)?;
        if resume.is_empty() {
            // The issues the pause waited for had ended.
            pause_when_done(&mut state);
        }
        anyhow::Ok((
            store,
            Loaded {
                state,
                failures,
                resume,
                ending,
            },
        ))
    })
    .await??;
    Ok(spawn_loaded(
        loaded, store, github, runner, workspace, config,
    ))
}

/// Starts the driver with the given state, which `store` already holds: the task that owns
/// the state, the poller that reads the queued milestones from `github`, and the worker
/// that takes issues through their steps. All run until every [`Handle`] is dropped.
pub fn spawn<G: Github, R: Runner, W: Workspace>(
    initial: DashboardState,
    store: Store,
    github: Arc<G>,
    runner: Arc<R>,
    workspace: Arc<W>,
    config: DriverConfig,
) -> Handle {
    let loaded = Loaded {
        state: initial,
        failures: 0,
        resume: Vec::new(),
        ending: Vec::new(),
    };
    spawn_loaded(loaded, store, github, runner, workspace, config)
}

fn spawn_loaded<G: Github, R: Runner, W: Workspace>(
    loaded: Loaded,
    store: Store,
    github: Arc<G>,
    runner: Arc<R>,
    workspace: Arc<W>,
    config: DriverConfig,
) -> Handle {
    let (commands, mut requests) = mpsc::channel::<Request>(16);
    let (reads_tx, mut reads) = mpsc::channel::<Read>(4);
    let (events_tx, mut events) = mpsc::channel::<Report>(16);
    let (state_tx, state_rx) = watch::channel(loaded.state);
    let store: SharedStore = Arc::new(Mutex::new(store));
    let kills: KillSlots = Arc::default();
    let shared_reads = Arc::new(Reads::default());
    shared_reads
        .interrupted
        .store(loaded.resume.len(), Ordering::SeqCst);
    let handle = Handle {
        commands,
        state: state_rx.clone(),
        store: Arc::clone(&store),
        remote: Arc::clone(&github) as Arc<dyn Remote>,
        sessions: Arc::clone(&runner) as Arc<dyn Sessions>,
        reads: Arc::clone(&shared_reads),
        kills: Arc::clone(&kills),
        config: config.clone(),
    };
    tokio::spawn(poll_loop(
        Arc::clone(&github),
        config.clone(),
        Arc::clone(&store),
        Arc::clone(&shared_reads),
        state_rx.clone(),
        reads_tx,
    ));
    let worker = Arc::new(Worker {
        github,
        runner,
        workspace,
        store: Arc::clone(&store),
        config,
        events: events_tx,
        reads: Arc::clone(&shared_reads),
        kills: Arc::clone(&kills),
        merging: tokio::sync::Mutex::default(),
    });
    tokio::spawn(worker.work(state_rx, loaded.resume, loaded.ending));

    let mut failures = loaded.failures;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some((command, reply)) = request else { break };
                    let mut next = state_tx.borrow().clone();
                    let order = command.clone();
                    let mut result = apply(&mut next, command);
                    if result.is_ok() {
                        let to_save = drivers_own(&next);
                        // Talks end with the daemon. They must not fail with the run log: one that
                        // cannot end would hold its issue for good.
                        let saved = match &order {
                            Command::Talk(_) | Command::TalkEnded { .. } => Ok(()),
                            _ => with_store(&store, move |store| store.save_state(&to_save)).await,
                        };
                        match saved {
                            Ok(()) => {
                                let before = state_tx.send_replace(next).queue();
                                let queue = state_tx.borrow().queue();
                                if queue.iter().any(|title| !before.contains(title)) {
                                    shared_reads.refresh.notify_one();
                                }
                                kills.lock().expect("kill lock poisoned").obey(&order);
                                if let Command::Dismiss {
                                    issue,
                                    kind: NeedsYouKind::MergeRefused,
                                } = order
                                {
                                    let mut retry =
                                        shared_reads.retry_merge.lock().expect("lock poisoned");
                                    retry.insert(issue);
                                    shared_reads.refresh.notify_one();
                                }
                            }
                            Err(error) => {
                                tracing::error!("cannot write the run log: {error:#}");
                                result = Err(CommandError::Storage(format!("{error:#}")));
                            }
                        }
                    }
                    // The sender may have gone away; the command was still applied.
                    let _ = reply.send(result);
                }
                Some(read) = reads.recv() => {
                    if read.epoch == shared_reads.epoch.load(Ordering::SeqCst) {
                        let before = drivers_own(&state_tx.borrow());
                        state_tx.send_if_modified(|state| apply_read(state, read));
                        let to_save = drivers_own(&state_tx.borrow());
                        // An issue that closed took its "needs you" items with it.
                        if before.needs_you != to_save.needs_you
                            && let Err(error) =
                                with_store(&store, move |store| store.save_state(&to_save)).await
                        {
                            tracing::error!("cannot write the run log: {error:#}");
                        }
                    }
                    shared_reads.arrived.send_modify(|count| *count += 1);
                }
                Some((event, applied)) = events.recv() => {
                    let mut next = state_tx.borrow().clone();
                    let mut next_failures = failures;
                    let ended = match &event {
                        Event::IssueEnded { issue, .. } => Some(issue.number),
                        _ => None,
                    };
                    let started = match &event {
                        Event::IssueStarted { issue, .. } => Some(issue.clone()),
                        _ => None,
                    };
                    let last = matches!(event, Event::NothingToResume);
                    apply_event(&mut next, &mut next_failures, event);
                    let on = |state: RunState| {
                        matches!(state, RunState::Running | RunState::Pausing)
                    };
                    if on(state_tx.borrow().run_state)
                        && !on(next.run_state)
                        && !last
                        && shared_reads.interrupted.load(Ordering::SeqCst) > 0
                    {
                        // Interrupted issues still go on; NothingToResume ends the pause.
                        next.run_state = RunState::Pausing;
                    }
                    // One the state did not take is not running.
                    let started = started.filter(|issue| next.runs(issue.number));
                    let changed = *state_tx.borrow() != next;
                    if changed || failures != next_failures || ended.is_some() {
                        let to_save = drivers_own(&next);
                        let saved = with_store(&store, move |store| {
                            if let Some(issue) = started {
                                let milestone = issue.milestone.as_deref().unwrap_or_default();
                                store.set_running(issue.number, milestone)?;
                            }
                            store.save_state(&to_save)?;
                            store.save_failures(next_failures)?;
                            if let Some(issue) = ended {
                                store.set_ended(issue)?;
                            }
                            Ok(())
                        })
                        .await;
                        if let Err(error) = saved {
                            // What happened, happened: show it even if the run log missed it.
                            tracing::error!("cannot write the run log: {error:#}");
                        }
                    }
                    failures = next_failures;
                    if ended.is_some() {
                        shared_reads.outdated();
                    }
                    if changed {
                        state_tx.send_replace(next);
                    }
                    let _ = applied.send(());
                }
            }
        }
    });
    handle
}

impl Kills {
    /// Pulls the switches an accepted command asks for.
    fn obey(&mut self, command: &Command) {
        match command {
            Command::Stop { issue: Some(issue) } => {
                let switches = [self.issues.remove(issue), self.talks.remove(issue)];
                switches.iter().flatten().for_each(KillSwitch::kill);
            }
            Command::Stop { issue: None } => {
                let issues = self.issues.drain().chain(self.talks.drain());
                issues
                    .map(|(_, switch)| switch)
                    .chain(self.pass.take())
                    .for_each(|switch| switch.kill());
            }
            // It may be about to merge a PR of the milestone that leaves.
            Command::Pause | Command::Unqueue { .. } => {
                if let Some(switch) = self.pass.take() {
                    switch.kill();
                }
            }
            _ => {}
        }
    }
}

/// Reads the queued milestones from GitHub every `interval`, and at once when the queue gets
/// a new one or a refresh is asked for. Ends when the driver task has ended.
async fn poll_loop<G: Github>(
    github: Arc<G>,
    config: DriverConfig,
    store: SharedStore,
    shared: Arc<Reads>,
    mut state: watch::Receiver<DashboardState>,
    reads: mpsc::Sender<Read>,
) {
    loop {
        let queue = state.borrow_and_update().queue();
        if queue.is_empty() {
            if state.wait_for(|s| !s.milestones.is_empty()).await.is_err() {
                return;
            }
            continue;
        }
        let epoch = shared.epoch.load(Ordering::SeqCst);
        // Before the read: one that ends meanwhile was still running for the picker's rules.
        let mut busy = shared.busy();
        // The dashboard says itself which session the owner talks to.
        busy.retain(|on| !on.talking);
        let (issues, errors) = read_milestones(&*github, &queue).await;
        let log = with_store(&store, |store| store.last_steps()).await;
        let milestones = queue
            .iter()
            .map(|title| {
                let groups = match (errors.get(title), &log) {
                    (Some(error), _) => Err(error.clone()),
                    (None, Err(error)) => Err(format!("{error:#}")),
                    (None, Ok(log)) => Ok(picker::groups(
                        &issues,
                        title,
                        &config.owner,
                        &config.no_auto_merge_labels,
                        log,
                        &busy,
                    )),
                };
                (title.clone(), groups)
            })
            .collect();
        let read = Read {
            milestones,
            at: now_unix(),
            epoch,
        };
        if reads.send(read).await.is_err() {
            return;
        }
        tokio::select! {
            () = tokio::time::sleep(config.interval) => {}
            () = shared.refresh.notified() => {}
            () = reads.closed() => return,
        }
    }
}

/// The issues of all these milestones in one list, so an issue finds a blocker's PR in another
/// one, and why a milestone could not be read, by title.
async fn read_milestones<G: Github>(
    github: &G,
    titles: &[String],
) -> (Vec<Issue>, HashMap<String, String>) {
    let mut issues = Vec::new();
    let mut errors = HashMap::new();
    for title in titles {
        match github.milestone_issues(title).await {
            Ok(read) => issues.extend(read),
            Err(error) => {
                tracing::warn!(milestone = %title, "cannot read it from GitHub: {error:#}");
                errors.insert(title.clone(), format!("{error:#}"));
            }
        }
    }
    (issues, errors)
}

/// Where an issue's run begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Implement,
    Review,
    Ci,
    /// Only the merge is left; the branch may have to be updated and CI to pass again.
    Merge,
}

impl Stage {
    /// The step the run log and the dashboard show for it.
    fn step(self) -> Step {
        match self {
            Self::Implement => Step::Implement,
            Self::Review => Step::Review,
            Self::Ci | Self::Merge => Step::Ci,
        }
    }
}

impl From<Step> for Stage {
    fn from(step: Step) -> Self {
        match step {
            Step::Implement => Self::Implement,
            Step::Review => Self::Review,
            Step::Ci => Self::Ci,
        }
    }
}

/// An issue the worker takes, and where its run begins.
struct Job {
    issue: Issue,
    branch: String,
    /// What the worktree starts from, when it has to be made.
    from: String,
    /// `None` when a PR is there already.
    base: Option<Base>,
    begin: Stage,
    /// The run log's row of the unfinished step a restart goes on with, and its attempt.
    row: Option<(i64, u32)>,
    /// The session to go on with instead of starting a fresh one, and what to tell it: without
    /// a prompt what a fresh one gets, after a talk with the owner.
    session: Option<(String, Option<&'static str>)>,
    /// What a fresh implement session has to know about earlier work on the issue.
    note: Option<String>,
    /// The owner handed back the issue's PR: its review begins with their comments.
    handed_back: bool,
    /// The driver assigns the issue itself, because no fresh implement session will.
    claim: bool,
    /// The `(PR, head)` a [`Stage::Merge`] job updates and merges.
    merges: Option<(u64, String)>,
}

/// What every step of one issue needs.
struct IssueCtx {
    milestone: String,
    number: u64,
    /// With the PR once there is one.
    issue: IssueRef,
    branch: String,
    worktree: PathBuf,
    kill: KillSignal,
}

/// How a session starts.
enum Start {
    Fresh(String),
    /// `fresh` starts a new session when `claude` no longer has this one.
    Resume {
        session_id: String,
        prompt: String,
        fresh: String,
    },
}

/// How an issue's wait for green CI begins.
#[derive(Default)]
struct CiRound {
    /// The row of the first CI step, when it has one already.
    row: Option<(i64, u32)>,
    /// The fix-ci session to go on with before the first look at CI.
    fix: Option<Start>,
    /// The head before an update-branch: the first wait looks only at a newer one.
    old_head: Option<String>,
}

/// What the between-issues pass remembers from one read to the next.
#[derive(Default)]
struct Tidy {
    /// `(issue, PR)`: merged PRs whose worktree is gone.
    removed: HashSet<(u64, u64)>,
    /// `(PR, head)` the driver merged, or tried to, or updated: once per head.
    taken: HashSet<(u64, String)>,
    /// `(PR, base)` the driver moved to a new base.
    retargeted: HashSet<(u64, String)>,
}

/// What the between-issues pass leaves to do.
enum Between {
    Nothing,
    /// It changed a milestone: read again before the pick.
    Changed,
    /// An approved PR has to be brought up to date and pass CI again before its merge.
    Finish(Box<Job>),
}

/// What came of starting a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launched {
    Yes,
    /// The owner's new orders came first: look at them.
    Refused,
    /// The owner is handing the issue back; the read after that shows what to do.
    HandedBack,
}

/// The part of the state the worker acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Orders {
    run_state: RunState,
    parallel: usize,
    queue: Vec<String>,
    /// A running session waits for the usage limit, which holds for new ones too.
    limited: bool,
}

impl From<&DashboardState> for Orders {
    fn from(state: &DashboardState) -> Self {
        Self {
            run_state: state.run_state,
            parallel: state.parallel as usize,
            queue: state.queue(),
            limited: state
                .running
                .iter()
                .any(|r| r.waiting_for_limit_until.is_some()),
        }
    }
}

/// What the worker remembers while it takes issues.
#[derive(Default)]
struct Desk {
    /// Interrupted issues a restart still has to go on with.
    resume: Vec<Interrupted>,
    /// Issues that were ending when the daemon ended, until that is finished.
    ending: Vec<Unended>,
    tidy: Tidy,
    /// One task per running issue.
    tasks: JoinSet<()>,
    /// The issue of each task, for one that panics.
    issues: HashMap<task::Id, IssueRef>,
}

/// The task that picks issues and starts a task for each one it takes.
struct Worker<G, R, W> {
    github: Arc<G>,
    runner: Arc<R>,
    workspace: Arc<W>,
    store: SharedStore,
    config: DriverConfig,
    events: mpsc::Sender<Report>,
    reads: Arc<Reads>,
    kills: KillSlots,
    /// Held from the read that decides on a merge until the merge: another one in between
    /// would put this PR behind `main` without anyone noticing.
    merging: tokio::sync::Mutex<()>,
}

impl<G: Github, R: Runner, W: Workspace> Worker<G, R, W> {
    /// While the pipeline runs and has room: pick the next issue (or go on with an interrupted
    /// one) and start its task; then wait for the next read of GitHub, an issue that ends or a
    /// new order from the owner. Ends when the driver task has ended.
    async fn work(
        self: Arc<Self>,
        mut state: watch::Receiver<DashboardState>,
        resume: Vec<Interrupted>,
        ending: Vec<Unended>,
    ) {
        let mut desk = Desk {
            resume,
            ending,
            ..Desk::default()
        };
        let mut reads = self.reads.arrived.subscribe();
        loop {
            // The switch comes first: a Stop from here on finds it.
            let switch = KillSwitch::default();
            self.kills.lock().expect("kill lock poisoned").pass = Some(switch.clone());
            reads.borrow_and_update();
            let orders = Orders::from(&*state.borrow_and_update());
            let on = orders.run_state == RunState::Running
                || (orders.run_state == RunState::Pausing && !desk.resume.is_empty());
            self.finish_endings(&mut desk).await;
            // Interrupted issues had their places before the restart.
            if on
                && (desk.tasks.len() < orders.parallel || !desk.resume.is_empty())
                && self
                    .take_issues(&orders, &state, &mut desk, &switch.signal())
                    .await
            {
                continue;
            }
            let ended = tokio::select! {
                read = reads.changed() => match read {
                    Ok(()) => continue,
                    Err(_) => return,
                },
                // Nobody else reads a milestone that left the queue while it was interrupted.
                () = tokio::time::sleep(self.config.interval), if on && !desk.resume.is_empty() => {
                    continue;
                }
                changed = state.wait_for(|s| Orders::from(s) != orders) => match changed {
                    Ok(_) => continue,
                    Err(_) => return,
                },
                Some(ended) = desk.tasks.join_next_with_id() => ended,
            };
            match ended {
                Ok((id, ())) => {
                    desk.issues.remove(&id);
                }
                Err(error) => {
                    tracing::error!("an issue's task ended: {error}");
                    if let Some(issue) = desk.issues.remove(&error.id()) {
                        let bug = "afterhours itself failed while it ran: see its log";
                        self.ended(issue, Ending::Failed(bug.to_owned())).await;
                    }
                }
            }
        }
    }

    /// Finishes what the end of the daemon cut off for the issues that were ending: keeps them
    /// from being picked again, and tells the owner. Those it cannot do stay on the list.
    async fn finish_endings(&self, desk: &mut Desk) {
        if desk.ending.is_empty() {
            return;
        }
        // The owner handed the others back meanwhile.
        let Ok(running) = with_store(&self.store, |store| store.running()).await else {
            return;
        };
        desk.ending
            .retain(|on| running.iter().any(|(issue, _)| *issue == on.issue));
        for unended in std::mem::take(&mut desk.ending) {
            if let Err(error) = self.finish_ending(&unended).await {
                tracing::warn!(
                    issue = unended.issue,
                    "cannot finish its end yet: {error:#}"
                );
                desk.ending.push(unended);
            }
        }
    }

    async fn finish_ending(&self, unended: &Unended) -> anyhow::Result<()> {
        let number = unended.issue;
        let issues = self.github.milestone_issues(&unended.milestone).await?;
        let found = issues.iter().find(|issue| issue.number == number);
        let Some(issue) = found.filter(|issue| issue.open) else {
            self.forget_running(number).await;
            return Ok(());
        };
        let mut ending = unended.ending.clone();
        if let Some(Ending::Stopped(question)) = &mut ending {
            if !issue.has_label(picker::NEEDS_DESIGN) {
                self.github.add_label(number, picker::NEEDS_DESIGN).await?;
            }
            *question = self.question(number, None).await;
        } else if issue.assignees.is_empty() {
            self.github.assign(number, &self.config.owner).await?;
        }
        match ending {
            Some(ending) => {
                let mut issue_ref = issue_ref(issue);
                issue_ref.pr = open_pr(issue).map(pr_link);
                self.publish(Event::IssueEnded {
                    issue: issue_ref,
                    ending,
                })
                .await;
            }
            None => self.forget_running(number).await,
        }
        Ok(())
    }

    /// The run log no longer goes on with this issue after a restart.
    async fn forget_running(&self, issue: u64) {
        if let Err(error) = with_store(&self.store, move |store| store.set_ended(issue)).await {
            tracing::error!("cannot write the run log: {error:#}");
        }
    }

    /// Fills the free places with issues. `true`: look again at once. `false`: nothing more to
    /// do until something changes.
    async fn take_issues(
        self: &Arc<Self>,
        orders: &Orders,
        state: &watch::Receiver<DashboardState>,
        desk: &mut Desk,
        kill: &KillSignal,
    ) -> bool {
        let mut titles = orders.queue.clone();
        for interrupted in &desk.resume {
            if !titles.contains(&interrupted.milestone) {
                titles.push(interrupted.milestone.clone());
            }
        }
        // A refused start is worth another look only when the owner's orders changed.
        let reordered = || Orders::from(&*state.borrow()) != *orders;
        // No issue's own merge comes between this read and what the pass does with it.
        let turn = self.merging.lock().await;
        // An issue that ends from here on looks as it did before it ended, so it waits for the
        // next read, like one that is not kept assigned yet.
        let mut before = self.reads.busy();
        before.extend(desk.ending.iter().map(|unended| Busy {
            number: unended.issue,
            milestone: Some(unended.milestone.clone()),
            auto_merge: true,
            merging: false,
            talking: false,
        }));
        let busy = || {
            let mut busy = self.reads.busy();
            let ended = |on: &&Busy| !busy.iter().any(|now| now.number == on.number);
            let ended: Vec<Busy> = before.iter().filter(ended).cloned().collect();
            busy.extend(ended);
            busy
        };
        let (issues, errors) = read_milestones(&*self.github, &titles).await;

        // First what a restart interrupted. One whose milestone cannot be read now waits.
        let had = desk.resume.len();
        match with_store(&self.store, |store| store.running()).await {
            // The owner handed the others back meanwhile.
            Ok(running) => desk
                .resume
                .retain(|on| running.iter().any(|(issue, _)| *issue == on.step.issue)),
            Err(error) => {
                tracing::error!("cannot read the run log: {error:#}");
                return false;
            }
        }
        while let Some(index) = desk
            .resume
            .iter()
            .position(|interrupted| !errors.contains_key(&interrupted.milestone))
        {
            let interrupted = desk.resume.remove(index);
            let step = interrupted.step.clone();
            let number = step.issue;
            match self.resume_job(step, &issues).await {
                Some(job) => {
                    let launched = self.launch(job, true, state, desk).await;
                    if launched != Launched::Yes {
                        // The next Start goes on with it.
                        desk.resume.insert(index, interrupted);
                        return launched == Launched::Refused && reordered();
                    }
                }
                None => self.forget_running(number).await,
            }
        }
        let left = desk.resume.len();
        self.reads.interrupted.store(left, Ordering::SeqCst);
        if left < had {
            if desk.resume.is_empty() {
                self.publish(Event::NothingToResume).await;
            }
            return true;
        }
        if orders.run_state != RunState::Running {
            return false;
        }

        let log = match with_store(&self.store, |store| store.last_steps()).await {
            Ok(log) => log,
            Err(error) => {
                tracing::error!("cannot read the run log: {error:#}");
                return false;
            }
        };
        let between = self
            .between_issues(&issues, &log, &busy(), &mut desk.tidy, kill)
            .await;
        drop(turn);
        match between {
            Between::Nothing => {}
            Between::Changed => {
                self.reads.outdated();
                return true;
            }
            // It needs a place like any other issue. A session that waits for the usage limit
            // does not matter: most need no session.
            Between::Finish(job) if desk.tasks.len() < orders.parallel => {
                return match self.launch(*job, false, state, desk).await {
                    Launched::Yes => true,
                    Launched::Refused => reordered(),
                    Launched::HandedBack => false,
                };
            }
            Between::Finish(_) => {}
        }
        loop {
            let next = picker::choose(
                &issues,
                &orders.queue,
                &self.config.owner,
                self.config.max_waiting_prs,
                &log,
                &busy(),
            );
            self.publish(Event::Holds(next.holds)).await;
            if orders.limited || desk.tasks.len() >= orders.parallel {
                return false;
            }
            let session = |step: &StepRecord| session_id_of(&self.config.data_dir, step);
            let job = match next.choice {
                Choice::Start(pick) => {
                    let last = log.get(&pick.issue.number);
                    start_job(pick.issue, pick.base, last, session)
                }
                Choice::Continue { issue, step } => {
                    match continue_job(issue, step, log.get(&issue.number), session) {
                        Some(job) => job,
                        None => return false,
                    }
                }
                Choice::Idle => return false,
            };
            match self.launch(job, false, state, desk).await {
                Launched::Yes => {}
                Launched::Refused => return reordered(),
                Launched::HandedBack => return false,
            }
        }
    }

    /// Shows the job's issue as running and starts its task, unless an order of the owner's
    /// came first: then nothing happened to the issue.
    async fn launch(
        self: &Arc<Self>,
        job: Job,
        resumed: bool,
        state: &watch::Receiver<DashboardState>,
        desk: &mut Desk,
    ) -> Launched {
        let number = job.issue.number;
        let never = &self.config.no_auto_merge_labels;
        let busy = Busy {
            number,
            milestone: job.issue.milestone.clone(),
            auto_merge: job.issue.has_label(picker::AUTO_MERGE)
                && !never.iter().any(|label| job.issue.has_label(label)),
            merging: job.begin == Stage::Merge,
            talking: false,
        };
        if !self.reads.take(busy) {
            return Launched::HandedBack;
        }
        let switch = KillSwitch::default();
        let signal = switch.signal();
        self.kills
            .lock()
            .expect("kill lock poisoned")
            .issues
            .insert(number, switch);
        // Show the issue as running before any work on it, so a Pause from now on lets it
        // finish.
        let mut issue = issue_ref(&job.issue);
        issue.pr = open_pr(&job.issue).map(pr_link);
        self.publish(Event::IssueStarted {
            issue: issue.clone(),
            step: job.begin.step(),
            at: now_unix(),
            transcript: (job.begin == Stage::Implement)
                .then(|| format!("/api/transcripts/{number}/setup.log")),
            resumed,
        })
        .await;
        // The state does not take one after a pause. One that a Stop ended since goes through
        // its run, which ends at once, so that it is recorded and stays with the owner.
        if !state.borrow().runs(number) && !signal.is_requested() {
            self.leave(number);
            return Launched::Refused;
        }
        if let Some(merges) = &job.merges {
            desk.tidy.taken.insert(merges.clone());
        }
        let worker = Arc::clone(self);
        let shown = issue.clone();
        let task = desk.tasks.spawn(async move {
            let ending = worker.run_issue(job, signal).await;
            match &ending {
                // The whole question is too long for the log.
                Ending::Stopped(_) => tracing::info!(issue = number, "stopped with a question"),
                _ => tracing::info!(issue = number, ?ending, "the issue ended"),
            }
            if matches!(ending, Ending::Failed(_) | Ending::Killed) {
                worker
                    .keep_claimed(issue.milestone.as_deref().unwrap_or_default(), number)
                    .await;
            }
            worker.ended(issue, ending).await;
        });
        desk.issues.insert(task.id(), shown);
        Launched::Yes
    }

    /// Reports how an issue ended. The next pick waits until the state shows it (a pause).
    async fn ended(&self, issue: IssueRef, ending: Ending) {
        let number = issue.number;
        self.publish(Event::IssueEnded { issue, ending }).await;
        self.leave(number);
    }

    /// The worker is done with the issue.
    fn leave(&self, number: u64) {
        self.kills
            .lock()
            .expect("kill lock poisoned")
            .issues
            .remove(&number);
        self.reads.busy.send_modify(|on| {
            on.remove(&number);
        });
    }

    /// The job that goes on with the issue a restart interrupted, or `None` (with the step
    /// ended) when its issue is no longer open in the milestone.
    async fn resume_job(&self, step: StepRecord, issues: &[Issue]) -> Option<Job> {
        let found = issues.iter().find(|issue| issue.number == step.issue);
        let Some(issue) = found.filter(|issue| issue.open) else {
            tracing::info!(issue = step.issue, "the interrupted issue is over");
            if step.outcome.is_none() {
                let outcome = match found {
                    Some(_) => store::Outcome::Done,
                    None => store::Outcome::Failed,
                };
                self.end_row(step.id, outcome).await;
            }
            return None;
        };
        let interrupted = step.outcome.is_none();
        let session = session_id_of(&self.config.data_dir, &step).filter(|_| interrupted);
        if interrupted
            && session.is_none()
            && let Some(job) = self.begin_again(&step, issue, issues).await
        {
            return Some(job);
        }
        let asked = open_pr(issue).is_none()
            && issue.assignees.is_empty()
            && issue.has_label(picker::NEEDS_DESIGN);
        if interrupted && step.step == Step::Implement && asked {
            // Its session had stopped with a question; only the run log did not know yet.
            self.end_row(step.id, store::Outcome::Stopped).await;
            self.publish(Event::IssueEnded {
                issue: issue_ref(issue),
                ending: Ending::Stopped(self.question(issue.number, None).await),
            })
            .await;
            return None;
        }
        let begin = match step.step {
            step if interrupted => step.into(),
            Step::Implement => Stage::Review,
            Step::Review | Step::Ci => Stage::Ci,
        };
        let branch = step
            .branch
            .clone()
            .unwrap_or_else(|| worktree::branch_name(issue));
        let base = (begin == Stage::Implement && open_pr(issue).is_none())
            .then(|| picker::base_of(issues, issue));
        let from = base.as_ref().map_or(branch.as_str(), Base::branch);
        Some(Job {
            from: format!("origin/{from}"),
            branch,
            issue: issue.clone(),
            base,
            begin,
            session: session.map(|session_id| (session_id, Some(INTERRUPTED_PROMPT))),
            note: None,
            handed_back: false,
            // An implement session claims the issue itself.
            claim: issue.assignees.is_empty() && begin != Stage::Implement,
            row: interrupted.then_some((step.id, step.attempt)),
            merges: None,
        })
    }

    /// The job of a run that was interrupted at `step`, its first one, before any session
    /// began: the same job again, made from where the run before it ended, so it keeps its
    /// base, its note and the session it was to go on with. `None` when `step` followed
    /// another step of the same run.
    async fn begin_again(&self, step: &StepRecord, issue: &Issue, issues: &[Issue]) -> Option<Job> {
        let number = issue.number;
        let steps = with_store(&self.store, move |store| store.steps_for_issue(number))
            .await
            .ok()?;
        let previous = steps.iter().rev().find(|other| other.id < step.id);
        if previous.is_some_and(|previous| follows(previous, step)) {
            return None;
        }
        let session = |step: &StepRecord| session_id_of(&self.config.data_dir, step);
        let mut job = match (step.step, open_pr(issue)) {
            (Step::Implement, None) => {
                start_job(issue, picker::base_of(issues, issue), previous, session)
            }
            (Step::Implement, Some(_)) => return None,
            (Step::Review | Step::Ci, _) => {
                continue_job(issue, picker::step_back(previous?), previous, session)?
            }
        };
        if job.begin.step() == step.step {
            job.row = Some((step.id, step.attempt));
        } else {
            self.return_messages(step.id).await;
            self.end_row(step.id, store::Outcome::Killed).await;
        }
        Some(job)
    }

    /// Takes one issue through its steps. One that fails after the owner's Stop was stopped.
    async fn run_issue(&self, job: Job, kill: KillSignal) -> Ending {
        let mut ctx = IssueCtx {
            milestone: job.issue.milestone.clone().unwrap_or_default(),
            number: job.issue.number,
            issue: issue_ref(&job.issue),
            worktree: self.workspace.path(&job.branch),
            branch: job.branch.clone(),
            kill,
        };
        let ending = self.take_through(&mut ctx, job).await;
        if !matches!(ending, Ending::Failed(_)) || !ctx.kill.is_requested() {
            return ending;
        }
        match ctx.issue.pr {
            Some(_) => self.stopped_before_the_merge(&ctx).await,
            None => Ending::Killed,
        }
    }

    /// Takes one issue through its worktree, implement, review, CI and the merge, from where
    /// its job begins.
    async fn take_through(&self, ctx: &mut IssueCtx, job: Job) -> Ending {
        // The first step's row comes before everything else, the claim included: whatever
        // ends the run, the run log knows that this round began.
        let mut row = match job.row {
            Some(row) => Some(row),
            None if job.begin == Stage::Merge => None,
            None => match self.open_row(ctx, job.begin.step()).await {
                Ok(row) => Some(row),
                Err(ending) => return ending,
            },
        };
        ctx.worktree = match self.set_up(ctx, &job).await {
            Ok(worktree) => worktree,
            Err(ending) => {
                if job.begin == Stage::Merge {
                    row = self.open_row(ctx, Step::Ci).await.ok();
                }
                return self.ended_early(row, ending).await;
            }
        };

        if job.begin == Stage::Implement {
            let mut fresh = implement_prompt(
                &self.config.implement,
                ctx.number,
                &ctx.branch,
                job.base.as_ref(),
            );
            if let Some(note) = &job.note {
                let _ = write!(fresh, "\n\n{note}");
            }
            let start = start_of(&job, fresh);
            if let Err(ending) = self
                .implement(ctx, job.issue.comment_count, row.take(), start)
                .await
            {
                return ending;
            }
        }
        let pr = match self.open_pr(ctx).await {
            Ok(pr) => pr,
            Err(ending) => return self.ended_early(row, ending).await,
        };
        ctx.issue.pr = Some(pr.clone());
        let pr = pr.number;
        if job.begin <= Stage::Review {
            let fresh = review_prompt(pr, job.handed_back);
            let start = if job.begin == Stage::Review {
                start_of(&job, fresh)
            } else {
                Start::Fresh(fresh)
            };
            if let Err(ending) = self.review(ctx, row.take(), start).await {
                return ending;
            }
        }
        if job.begin <= Stage::Ci {
            let mut round = CiRound::default();
            if job.begin == Stage::Ci {
                round.row = row.take();
                // With a session, fix-ci ran in the step; else the driver waited for CI.
                round.fix = match start_of(&job, fix_ci_prompt(pr, job.handed_back)) {
                    Start::Fresh(_) => None,
                    resume => Some(resume),
                };
            }
            let ending = self.ci(ctx, pr, round).await;
            if ending != Ending::Done {
                return ending;
            }
        }
        self.merge_or_hand_over(ctx, pr).await
    }

    /// Claims the job's issue, when no session will, and gets its worktree ready.
    async fn set_up(&self, ctx: &IssueCtx, job: &Job) -> Result<PathBuf, Ending> {
        let number = ctx.number;
        if job.claim
            && let Err(error) = self.github.assign(number, &self.config.owner).await
        {
            return Err(Ending::Failed(format!(
                "cannot assign #{number} on GitHub: {error:#}"
            )));
        }
        let prepared = self
            .workspace
            .prepare(number, &job.branch, &job.from, ctx.kill.clone())
            .await;
        match prepared {
            Ok(Prepared::Ready(worktree)) => Ok(worktree),
            Ok(Prepared::Killed) => Err(Ending::Killed),
            Err(error) => Err(Ending::Failed(format!(
                "cannot create the worktree: {error:#}"
            ))),
        }
    }

    /// Ends the step whose session or CI wait never began.
    async fn ended_early(&self, row: Option<(i64, u32)>, ending: Ending) -> Ending {
        if let Some((row, _)) = row {
            let outcome = match ending {
                Ending::Killed => store::Outcome::Killed,
                _ => store::Outcome::Failed,
            };
            self.end_row(row, outcome).await;
        }
        ending
    }

    /// An issue that stopped or failed stays assigned, so the driver does not take it again
    /// before the owner hands it back, even when it ended before its session claimed it.
    async fn keep_claimed(&self, milestone: &str, number: u64) {
        let unassigned = match self.github.milestone_issues(milestone).await {
            Ok(issues) => issues
                .iter()
                .any(|issue| issue.number == number && issue.open && issue.assignees.is_empty()),
            Err(_) => true,
        };
        if unassigned && let Err(error) = self.github.assign(number, &self.config.owner).await {
            tracing::warn!(issue = number, "cannot assign the issue: {error:#}");
        }
    }

    /// Between issues: merges every PR of the milestone the gate lets through (an
    /// interrupted merge step, or `auto-merge` added after the hand-over), points a PR whose
    /// base PR merged at that one's base, and removes the worktree and local branch of every
    /// merged PR, whoever merged it. A worktree it must keep is in "needs you" until it is
    /// gone; a merge GitHub refused is not tried again at the same head.
    ///
    /// It merges one PR per read: the merge puts the others behind their base, which only a
    /// new read shows. Issues that run are left alone: their own run merges them. A Stop or
    /// Pause (`kill`) ends the pass before its next write.
    async fn between_issues(
        &self,
        issues: &[Issue],
        log: &LastSteps,
        busy: &[Busy],
        tidy: &mut Tidy,
        kill: &KillSignal,
    ) -> Between {
        let mut changed = false;
        let mut finish = None;
        let retry = std::mem::take(&mut *self.reads.retry_merge.lock().expect("lock poisoned"));
        for issue in issues.iter().filter(|issue| retry.contains(&issue.number)) {
            for pr in &issue.pull_requests {
                tidy.taken.retain(|(number, _)| *number != pr.number);
            }
        }
        // Two at a time would only put each other behind again.
        let finishing = busy.iter().any(|on| on.merging);
        let runs = |number: u64| busy.iter().any(|on| on.number == number);
        // Another issue may list the PR or the branch a session works on too.
        let in_use: Vec<&PullRequest> = issues
            .iter()
            .filter(|issue| runs(issue.number))
            .flat_map(|issue| &issue.pull_requests)
            .collect();
        let taken_branches: Vec<&str> = busy
            .iter()
            .filter_map(|on| log.get(&on.number)?.branch.as_deref())
            .chain(in_use.iter().map(|pr| pr.head_branch.as_str()))
            .collect();
        let free = |pr: &&PullRequest| {
            !in_use.iter().any(|used| used.number == pr.number)
                && !taken_branches.contains(&pr.head_branch.as_str())
        };
        for issue in issues.iter().filter(|issue| !runs(issue.number)) {
            for pr in issue.pull_requests.iter().filter(free) {
                if kill.is_requested() {
                    return Between::Changed;
                }
                match pr.state {
                    PrState::Open
                        if issue.open
                            && picker::back_at(issue, &self.config.owner, log).is_none() =>
                    {
                        if let Some(base) = new_base(issues, pr) {
                            let target = (pr.number, base.to_owned());
                            if !tidy.retargeted.contains(&target)
                                && self.retarget(issue.number, pr, base).await
                            {
                                tidy.retargeted.insert(target);
                                changed = true;
                            }
                            continue;
                        }
                        let taken = (pr.number, pr.head_commit.clone());
                        if tidy.taken.contains(&taken) {
                            continue;
                        }
                        let decision = picker::merge_decision(
                            issue,
                            pr,
                            issues,
                            &self.config.owner,
                            &self.config.no_auto_merge_labels,
                            log,
                        );
                        match decision {
                            MergeDecision::Merge => {
                                tidy.taken.insert(taken);
                                match self.merge(issue.number, pr).await {
                                    Ok(()) => return Between::Changed,
                                    Err(error) => {
                                        self.publish(Event::MergeRefused {
                                            issue: IssueRef {
                                                pr: Some(pr_link(pr)),
                                                ..issue_ref(issue)
                                            },
                                            reason: format!(
                                                "cannot merge PR #{}: {error:#}",
                                                pr.number
                                            ),
                                        })
                                        .await;
                                    }
                                }
                            }
                            MergeDecision::UpdateBranch | MergeDecision::Conflict
                                if finish.is_none() && !finishing =>
                            {
                                finish = Some(finish_job(issue, pr));
                            }
                            MergeDecision::UpdateBranch
                            | MergeDecision::Conflict
                            | MergeDecision::Undecided
                            | MergeDecision::Wait(_) => {}
                        }
                    }
                    PrState::Merged
                        if !tidy.removed.contains(&(issue.number, pr.number))
                            && left_over(issues, log, pr) =>
                    {
                        self.remove_worktree(issue, pr, tidy).await;
                    }
                    _ => {}
                }
            }
        }
        match finish {
            _ if changed => Between::Changed,
            Some(job) => Between::Finish(Box::new(job)),
            None => Between::Nothing,
        }
    }

    async fn remove_worktree(&self, issue: &Issue, pr: &PullRequest, tidy: &mut Tidy) {
        match self
            .workspace
            .remove(&pr.head_branch, &pr.head_commit)
            .await
        {
            Ok(Removal::Removed) => {
                tracing::info!(
                    issue = issue.number,
                    branch = %pr.head_branch,
                    "removed the merged PR's worktree"
                );
                tidy.removed.insert((issue.number, pr.number));
                self.publish(Event::WorktreeGone {
                    issue: issue.number,
                })
                .await;
            }
            Ok(Removal::Absent) => {
                tidy.removed.insert((issue.number, pr.number));
                self.publish(Event::WorktreeGone {
                    issue: issue.number,
                })
                .await;
            }
            Ok(Removal::Refused(reason)) => {
                let path = self.workspace.path(&pr.head_branch);
                let reason = format!("{reason} ({})", path.display());
                self.publish(Event::WorktreeKept {
                    issue: IssueRef {
                        pr: Some(pr_link(pr)),
                        ..issue_ref(issue)
                    },
                    reason,
                })
                .await;
            }
            Err(error) => tracing::warn!(
                issue = issue.number,
                branch = %pr.head_branch,
                "cannot remove the merged PR's worktree: {error:#}"
            ),
        }
    }

    /// Points `pr` at `base`, now that the PR it was stacked on merged there.
    async fn retarget(&self, number: u64, pr: &PullRequest, base: &str) -> bool {
        match self.github.retarget(pr.number, base).await {
            Ok(()) => {
                tracing::info!(issue = number, pr = pr.number, %base, "retargeted");
                true
            }
            Err(error) => {
                tracing::warn!(issue = number, pr = pr.number, "cannot retarget: {error:#}");
                false
            }
        }
    }

    /// Merges `pr` of issue `number` at the head the gate saw, through the GitHub API.
    async fn merge(&self, number: u64, pr: &PullRequest) -> anyhow::Result<()> {
        let result = self
            .github
            .merge(pr.number, &pr.head_commit, self.config.merge_method)
            .await;
        match &result {
            Ok(()) => tracing::info!(issue = number, pr = pr.number, "merged"),
            Err(error) => tracing::warn!(issue = number, pr = pr.number, "cannot merge: {error:#}"),
        }
        result
    }

    /// Merge or hand over: merges the PR when the gate lets it through, updating a branch
    /// behind main first (CI, with its fix-ci sessions, must pass again), and otherwise
    /// leaves it to the owner, whose "waiting for your merge" group shows it.
    async fn merge_or_hand_over(&self, ctx: &IssueCtx, pr: u64) -> Ending {
        let mut updates = 0;
        // Counts the most issues that ran at once: those that are through by now put this PR
        // behind too.
        let mut most = 0;
        let mut undecided = 0;
        let mut resolved = false;
        let mut kill = ctx.kill.clone();
        loop {
            most = MAX_UPDATES.saturating_mul(self.running()).max(most);
            // Until this round's merge or update is through, no other issue merges.
            let turn = self.merging.lock().await;
            if kill.is_requested() {
                return self.stopped_before_the_merge(ctx).await;
            }
            let issue = match self.read_issue(ctx).await {
                Ok(issue) => issue,
                Err(error) => {
                    return Ending::Failed(format!(
                        "cannot read #{} from GitHub before the merge: {error:#}",
                        ctx.number
                    ));
                }
            };
            let Some(found) = issue.pull_requests.iter().find(|p| p.number == pr) else {
                return Ending::Failed(format!("PR #{pr} no longer closes #{}", ctx.number));
            };
            if found.state == PrState::Merged {
                return Ending::Done;
            }
            // Reading GitHub took a while.
            if kill.is_requested() {
                return self.stopped_before_the_merge(ctx).await;
            }
            match merge_gate(
                &issue,
                found,
                &self.config.owner,
                &self.config.no_auto_merge_labels,
            ) {
                MergeDecision::Wait(reason) => {
                    tracing::info!(issue = ctx.number, pr, %reason, "waits for the owner's merge");
                    return Ending::Done;
                }
                // The between-issues pass asks again at every later read.
                MergeDecision::Undecided if undecided >= MAX_UNDECIDED_READS => {
                    tracing::info!(
                        issue = ctx.number,
                        pr,
                        "GitHub has not decided on the merge"
                    );
                    return Ending::Done;
                }
                MergeDecision::Undecided => {
                    undecided += 1;
                    drop(turn);
                    tokio::select! {
                        () = tokio::time::sleep(self.config.interval) => {}
                        () = kill.requested() => {}
                    }
                }
                MergeDecision::Merge => {
                    return match self.merge(ctx.number, found).await {
                        Ok(()) => Ending::Done,
                        Err(error) => Ending::Failed(format!("cannot merge PR #{pr}: {error:#}")),
                    };
                }
                MergeDecision::Conflict if resolved => {
                    // The failed step also keeps the next pass from trying again.
                    self.failed_step(ctx).await;
                    return Ending::Failed(format!(
                        "PR #{pr} conflicts with main, and the session could not resolve it"
                    ));
                }
                MergeDecision::Conflict => {
                    drop(turn);
                    tracing::info!(issue = ctx.number, pr, "conflicts with main");
                    resolved = true;
                    undecided = 0;
                    let round = CiRound {
                        fix: Some(Start::Fresh(conflict_prompt(pr))),
                        ..CiRound::default()
                    };
                    let ending = self.ci(ctx, pr, round).await;
                    if ending != Ending::Done {
                        return ending;
                    }
                }
                MergeDecision::UpdateBranch => {
                    if updates >= most {
                        return Ending::Failed(format!(
                            "PR #{pr} fell behind main {updates} times while CI ran: \
                             merge it yourself"
                        ));
                    }
                    let old_head = found.head_commit.clone();
                    if let Err(error) = self.github.update_branch(pr, &old_head).await {
                        return Ending::Failed(format!(
                            "cannot update PR #{pr} with main: {error:#}"
                        ));
                    }
                    drop(turn);
                    tracing::info!(issue = ctx.number, pr, "updated with main");
                    updates += 1;
                    undecided = 0;
                    let round = CiRound {
                        old_head: Some(old_head),
                        ..CiRound::default()
                    };
                    let ending = self.ci(ctx, pr, round).await;
                    if ending != Ending::Done {
                        return ending;
                    }
                }
            }
        }
    }

    /// How many issues run now.
    fn running(&self) -> u32 {
        u32::try_from(self.reads.busy.borrow().len().max(1)).unwrap_or(u32::MAX)
    }

    /// Records that the merge failed between two steps.
    async fn failed_step(&self, ctx: &IssueCtx) {
        if let Ok((row, _)) = self.open_row(ctx, Step::Ci).await {
            self.end_row(row, store::Outcome::Failed).await;
        }
    }

    /// The owner's Stop came between two steps. The run log says so, or the next Start would
    /// merge the PR they stopped.
    async fn stopped_before_the_merge(&self, ctx: &IssueCtx) -> Ending {
        if let Ok((row, _)) = self.open_row(ctx, Step::Ci).await {
            self.end_row(row, store::Outcome::Killed).await;
        }
        Ending::Killed
    }

    /// Implement: a session runs the project's implement command, then GitHub says how it
    /// went. `row` is the step's row in the run log and its attempt, when it has one.
    async fn implement(
        &self,
        ctx: &IssueCtx,
        comments_before: u32,
        row: Option<(i64, u32)>,
        start: Start,
    ) -> Result<(), Ending> {
        let (row, attempt) = match row {
            Some(row) => row,
            None => self.open_row(ctx, Step::Implement).await?,
        };
        let outcome = self
            .session(ctx, Step::Implement, row, attempt, start)
            .await?;
        let error = self.session_error(row, Step::Implement, &outcome).await?;
        let after = self.read_issue(ctx).await.map_err(|error| {
            Ending::Failed(format!(
                "cannot read #{} from GitHub after the implement session: {error:#}",
                ctx.number
            ))
        });
        let after = match after {
            Ok(after) => after,
            Err(ending) => {
                self.end_row(row, store::Outcome::Failed).await;
                return Err(ending);
            }
        };
        let outcome = implement_outcome(comments_before, &after);
        let new = Some(after.comment_count.saturating_sub(comments_before));
        self.end_row(row, outcome).await;
        match outcome {
            store::Outcome::Done => {
                // The assignee says whose turn it is: without one, the owner has handed the
                // issue back.
                if after.assignees.is_empty()
                    && let Err(error) = self.github.assign(ctx.number, &self.config.owner).await
                {
                    tracing::warn!(issue = ctx.number, "cannot assign the issue: {error:#}");
                }
                Ok(())
            }
            store::Outcome::Stopped if after.has_label(picker::NEEDS_DESIGN) => {
                Err(Ending::Stopped(self.question(ctx.number, new).await))
            }
            store::Outcome::Stopped => Err(match self.add_needs_design(ctx).await {
                Ok(()) => Ending::Stopped(self.question(ctx.number, new).await),
                Err(error) => Ending::Failed(format!(
                    "stopped with a question on the issue, but cannot add needs-design: \
                     {error:#}"
                )),
            }),
            store::Outcome::Failed | store::Outcome::Killed => {
                Err(Ending::Failed(error.unwrap_or_else(|| {
                    "the implement session ended without a PR or a question".to_owned()
                })))
            }
        }
    }

    /// Without the label the driver would take the issue again before its question is
    /// answered.
    async fn add_needs_design(&self, ctx: &IssueCtx) -> anyhow::Result<()> {
        let mut tries = 1;
        loop {
            let added = self
                .github
                .add_label(ctx.number, picker::NEEDS_DESIGN)
                .await;
            match added {
                Err(error) if tries < LABEL_TRIES => {
                    tracing::warn!(issue = ctx.number, "cannot add needs-design: {error:#}");
                    tries += 1;
                    tokio::time::sleep(self.config.interval).await;
                }
                result => return result,
            }
        }
    }

    /// Review: a session runs the review skill on the PR.
    async fn review(
        &self,
        ctx: &IssueCtx,
        row: Option<(i64, u32)>,
        start: Start,
    ) -> Result<(), Ending> {
        let (row, attempt) = match row {
            Some(row) => row,
            None => self.open_row(ctx, Step::Review).await?,
        };
        let outcome = self.session(ctx, Step::Review, row, attempt, start).await?;
        if let Some(error) = self.session_error(row, Step::Review, &outcome).await? {
            self.end_row(row, store::Outcome::Failed).await;
            return Err(Ending::Failed(format!(
                "the review session failed: {error}"
            )));
        }
        self.end_row(row, store::Outcome::Done).await;
        Ok(())
    }

    /// CI: wait for CI on the PR's head commit; red starts a fix-ci session, at most
    /// [`MAX_FIX_CI`] times, counted from the run log, so a restart gives no new ones. Each
    /// wait (with its fix-ci session) is one `ci` step.
    async fn ci(&self, ctx: &IssueCtx, pr: u64, mut round: CiRound) -> Ending {
        loop {
            let (row, attempt) = match round.row.take() {
                Some(row) => row,
                None => match self.open_row(ctx, Step::Ci).await {
                    Ok(row) => row,
                    Err(ending) => return ending,
                },
            };
            if let Some(start) = round.fix.take() {
                if let Err(ending) = self.fix_ci(ctx, row, attempt, start, None).await {
                    return ending;
                }
                continue;
            }
            self.started(&ctx.issue, Step::Ci, None).await;
            let old_head = round.old_head.take();
            let wait = self.wait_for_ci(ctx, pr, old_head.as_deref()).await;
            let number = ctx.number;
            let steps = with_store(&self.store, move |store| store.steps_for_issue(number)).await;
            let waits = match steps {
                Ok(steps) => ci_waits(&steps, row),
                Err(error) => return Ending::Failed(format!("the run log failed: {error:#}")),
            };
            match ci_next(wait, waits) {
                CiNext::Done => {
                    self.end_row(row, store::Outcome::Done).await;
                    return Ending::Done;
                }
                CiNext::Fail(reason) => {
                    self.end_row(row, store::Outcome::Failed).await;
                    return Ending::Failed(reason);
                }
                CiNext::Killed => {
                    self.end_row(row, store::Outcome::Killed).await;
                    return Ending::Killed;
                }
                CiNext::Fix { head } => {
                    let start = Start::Fresh(fix_ci_prompt(pr, false));
                    if let Err(ending) = self.fix_ci(ctx, row, attempt, start, Some(&head)).await {
                        return ending;
                    }
                }
            }
        }
    }

    /// One fix-ci session in CI step `row`. When `red_head` is known, a session that leaves
    /// the PR's head where it was pushed no fix, which ends the issue.
    async fn fix_ci(
        &self,
        ctx: &IssueCtx,
        row: i64,
        attempt: u32,
        start: Start,
        red_head: Option<&str>,
    ) -> Result<(), Ending> {
        let outcome = self.session(ctx, Step::Ci, row, attempt, start).await?;
        if let Some(error) = self.session_error(row, Step::Ci, &outcome).await? {
            self.end_row(row, store::Outcome::Failed).await;
            return Err(Ending::Failed(format!(
                "the fix-ci session failed: {error}"
            )));
        }
        if let Some(red_head) = red_head {
            let head = self
                .read_issue(ctx)
                .await
                .ok()
                .and_then(|issue| open_pr(&issue).map(|pr| pr.head_commit.clone()));
            if head.as_deref() == Some(red_head) {
                self.end_row(row, store::Outcome::Failed).await;
                return Err(Ending::Failed(
                    "CI is red and the fix-ci session pushed no fix: see the PR's comments"
                        .to_owned(),
                ));
            }
        }
        self.end_row(row, store::Outcome::Done).await;
        Ok(())
    }

    /// Looks at the PR every `interval` until its head commit's CI is decided, it shows no
    /// checks for [`DriverConfig::no_checks_grace`], it is merged or closed, or a kill comes.
    /// While its head is still `old_head` (an update-branch not yet done), CI is not read.
    async fn wait_for_ci(&self, ctx: &IssueCtx, pr: u64, old_head: Option<&str>) -> CiWait {
        let started = Instant::now();
        let mut kill = ctx.kill.clone();
        loop {
            if kill.is_requested() {
                return CiWait::Killed;
            }
            match self.read_issue_once(ctx).await {
                Ok(issue) => {
                    if let Some(pr) = issue.pull_requests.iter().find(|p| p.number == pr) {
                        let stale = pr.state == PrState::Open
                            && old_head.is_some_and(|old| old == pr.head_commit);
                        if stale && started.elapsed() >= self.config.no_checks_grace {
                            return CiWait::Stale;
                        }
                        match (pr.state, pr.ci) {
                            (PrState::Open, _) if stale => {}
                            (PrState::Merged, _) => return CiWait::Merged,
                            (PrState::Closed, _) => return CiWait::Closed,
                            (PrState::Open, CiStatus::Success) => return CiWait::Green,
                            (PrState::Open, CiStatus::Failure) => {
                                return CiWait::Red {
                                    head: pr.head_commit.clone(),
                                };
                            }
                            (PrState::Open, CiStatus::None)
                                if started.elapsed() >= self.config.no_checks_grace =>
                            {
                                return CiWait::NoChecks;
                            }
                            (PrState::Open, CiStatus::None | CiStatus::Pending) => {}
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(issue = ctx.number, "cannot read CI: {error:#}");
                }
            }
            tokio::select! {
                () = tokio::time::sleep(self.config.interval) => {}
                () = kill.requested() => return CiWait::Killed,
            }
        }
    }

    /// The issue's open PR, read from GitHub.
    async fn open_pr(&self, ctx: &IssueCtx) -> Result<PrLink, Ending> {
        let issue = self.read_issue(ctx).await.map_err(|error| {
            Ending::Failed(format!(
                "cannot read #{} from GitHub: {error:#}",
                ctx.number
            ))
        })?;
        open_pr(&issue)
            .map(pr_link)
            .ok_or_else(|| Ending::Failed(format!("#{} has no open PR", ctx.number)))
    }

    /// Runs (or resumes) the session of step `row`: publishes the step, waits out usage
    /// limits and resumes after them, and records the session id. `Err` when `claude`
    /// could not start; the row is then ended as failed.
    async fn session(
        &self,
        ctx: &IssueCtx,
        step: Step,
        row: i64,
        attempt: u32,
        start: Start,
    ) -> Result<runner::Outcome, Ending> {
        let transcript = Some(transcript_url(ctx.number, step, attempt));
        let started_at = now_unix();
        self.publish(Event::StepStarted {
            issue: ctx.issue.clone(),
            step,
            at: started_at,
            transcript: transcript.clone(),
        })
        .await;
        let spec = |prompt: String, says: &[String]| RunSpec {
            cwd: ctx.worktree.clone(),
            prompt,
            says: says.to_vec(),
            inbox: Inbox::default(),
            plugin_dir: self.config.plugin_dir.clone(),
            transcript: runner::transcript_path(
                &self.config.data_dir,
                ctx.number,
                step_slug(step),
                attempt,
            ),
            timeout: self.config.step_timeout,
            kill: ctx.kill.clone(),
        };
        // What the owner wrote on the dashboard goes to the issue's next session, whichever it
        // is.
        let says = self.take_messages(ctx.number, row).await;
        let messages = with_intro(&says);
        let start = match start {
            Start::Fresh(prompt) => Start::Fresh(prompt + &messages),
            Start::Resume {
                session_id,
                prompt,
                fresh,
            } => Start::Resume {
                session_id,
                prompt: prompt + &messages,
                fresh: fresh + &messages,
            },
        };
        let (mut result, fresh_prompt) = match start {
            Start::Fresh(prompt) => {
                let result = self.run(ctx, row, None, spec(prompt.clone(), &says)).await;
                (result, prompt)
            }
            Start::Resume {
                session_id,
                prompt,
                fresh,
            } => {
                self.record_session(row, &session_id).await;
                let result = self
                    .run(ctx, row, Some(&session_id), spec(prompt, &says))
                    .await;
                let gone = matches!(
                    &result,
                    Ok(runner::Outcome { end: End::Failed { error, .. }, .. })
                        if error.contains(NO_CONVERSATION)
                );
                if gone {
                    tracing::warn!(
                        issue = ctx.number,
                        %session_id,
                        "claude no longer has the session: starting a fresh one"
                    );
                    // The transcript shows the owner's words already.
                    let fresh = fresh + &self.told_again(row).await;
                    let result = self.run(ctx, row, None, spec(fresh.clone(), &[])).await;
                    (result, fresh)
                } else {
                    (result, fresh)
                }
            }
        };
        loop {
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.return_messages(row).await;
                    self.end_row(row, store::Outcome::Failed).await;
                    return Err(Ending::Failed(format!("cannot run claude: {error:#}")));
                }
            };
            match &outcome.session_id {
                Some(session_id) => {
                    self.record_session(row, session_id).await;
                    self.log(move |store| store.clear_talked_to(row)).await;
                }
                None => self.return_messages(row).await,
            }
            let resets_at = match outcome.end {
                End::UsageLimit { resets_at } => resets_at,
                End::Completed { .. } => {
                    self.log(move |store| store.settle_told(row)).await;
                    return Ok(outcome);
                }
                _ => {
                    self.log(move |store| store.return_told(row)).await;
                    return Ok(outcome);
                }
            };
            let now = now_unix();
            let until = match resets_at {
                Some(resets_at) if resets_at > now => resets_at,
                // The reset has passed, yet the session is still refused.
                Some(_) => now + LIMIT_AGAIN_SECONDS,
                None => now + LIMIT_RETRY_SECONDS,
            };
            let issue = ctx.number;
            self.publish(Event::WaitingForLimit { issue, until }).await;
            let mut kill = ctx.kill.clone();
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(until - now)) => {}
                () = kill.requested() => {
                    self.log(move |store| store.return_told(row)).await;
                    return Ok(runner::Outcome { session_id: outcome.session_id, end: End::Killed });
                }
            }
            self.publish(Event::StepStarted {
                issue: ctx.issue.clone(),
                step,
                at: started_at,
                transcript: transcript.clone(),
            })
            .await;
            let told = self.told_again(row).await;
            result = match outcome.session_id {
                Some(session_id) => {
                    let spec = spec(format!("{LIMIT_RESET_PROMPT}{told}"), &[]);
                    self.run(ctx, row, Some(&session_id), spec).await
                }
                None => {
                    let spec = spec(format!("{fresh_prompt}{told}"), &[]);
                    self.run(ctx, row, None, spec).await
                }
            };
        }
    }

    /// Runs one turn of a session that takes the owner's messages meanwhile.
    async fn run(
        &self,
        ctx: &IssueCtx,
        row: i64,
        resume: Option<&str>,
        spec: RunSpec,
    ) -> anyhow::Result<runner::Outcome> {
        let listener = Listener {
            inbox: spec.inbox.clone(),
            intro: LIVE_INTRO,
            row: Some(row),
        };
        let _line = self.reads.listen(ctx.number, listener);
        match resume {
            Some(session_id) => self.runner.resume(session_id, spec).await,
            None => self.runner.run(spec).await,
        }
    }

    /// What the issue's session asked in one of the `new` comments, if the driver can tell. A
    /// restart does not know how many are new: then only a marked one after the owner's last
    /// words counts.
    async fn question(&self, issue: u64, new: Option<u32>) -> Option<String> {
        let comments = match self.github.recent_comments(issue).await {
            Ok(comments) => comments,
            Err(error) => {
                tracing::warn!(issue, "cannot read the question: {error:#}");
                return None;
            }
        };
        let new = match new {
            Some(new) => new as usize,
            None => {
                let marked = |comment: &&CommentText| comment.body.contains(plugin::MARK);
                comments.iter().rev().take_while(marked).count()
            }
        };
        question_of(&comments, &self.config.owner, new)
    }

    /// The owner's messages to the issue that no session got yet.
    async fn take_messages(&self, issue: u64, row: i64) -> Vec<String> {
        with_store(&self.store, move |store| store.take_messages(issue, row))
            .await
            .unwrap_or_else(|error| {
                tracing::error!(issue, "cannot read the owner's messages: {error:#}");
                Vec::new()
            })
    }

    /// The session of step `row` never began: the issue's next one gets the messages.
    async fn return_messages(&self, row: i64) {
        self.log(move |store| store.return_messages(row)).await;
    }

    /// What the owner told the session of step `row` without a sign that it read it, for the
    /// end of its next prompt.
    async fn told_again(&self, row: i64) -> String {
        let told = with_store(&self.store, move |store| store.take_told(row)).await;
        with_intro(&told.unwrap_or_else(|error| {
            tracing::error!("cannot read the owner's messages: {error:#}");
            Vec::new()
        }))
    }

    /// Notes something in the run log. The issue goes on without it.
    async fn log(&self, work: impl FnOnce(&mut Store) -> anyhow::Result<()> + Send + 'static) {
        if let Err(error) = with_store(&self.store, work).await {
            tracing::error!("cannot write the run log: {error:#}");
        }
    }

    /// For a finished session: `Err` (with the row ended) when it was killed or timed out,
    /// else the error it failed with, if any. Whether the step failed is the caller's call.
    async fn session_error(
        &self,
        row: i64,
        step: Step,
        outcome: &runner::Outcome,
    ) -> Result<Option<String>, Ending> {
        match &outcome.end {
            End::Killed => {
                self.end_row(row, store::Outcome::Killed).await;
                Err(Ending::Killed)
            }
            End::TimedOut => {
                self.end_row(row, store::Outcome::Failed).await;
                Err(Ending::Failed(format!(
                    "the {} session ran past the step timeout",
                    step_slug(step)
                )))
            }
            End::Failed { error, .. } => Ok(Some(error.clone())),
            End::Completed { .. } | End::UsageLimit { .. } => Ok(None),
        }
    }

    /// Reports an event and waits until the state shows it. `false` when the driver task
    /// has ended, which means the daemon is ending.
    async fn publish(&self, event: Event) -> bool {
        let (applied, done) = oneshot::channel();
        self.events.send((event, applied)).await.is_ok() && done.await.is_ok()
    }

    async fn started(&self, issue: &IssueRef, step: Step, transcript: Option<String>) {
        self.publish(Event::StepStarted {
            issue: issue.clone(),
            step,
            at: now_unix(),
            transcript,
        })
        .await;
    }

    /// Records a step as it starts and returns its row and its attempt, which counts on from
    /// the issue's earlier runs. `Err` ends the issue when the run log fails.
    async fn open_row(&self, ctx: &IssueCtx, step: Step) -> Result<(i64, u32), Ending> {
        let mut new = NewStep {
            issue: ctx.number,
            step,
            attempt: 1,
            session_id: None,
            worktree: Some(ctx.worktree.clone()),
            branch: Some(ctx.branch.clone()),
            started_at: now_unix(),
        };
        with_store(&self.store, move |store| {
            new.attempt = store.next_attempt(new.issue, step)?;
            Ok((store.start_step(&new)?, new.attempt))
        })
        .await
        .map_err(|error| Ending::Failed(format!("the run log failed: {error:#}")))
    }

    async fn record_session(&self, row: i64, session_id: &str) {
        let session_id = session_id.to_owned();
        if let Err(error) = with_store(&self.store, move |store| {
            store.set_session_id(row, &session_id)
        })
        .await
        {
            tracing::error!("cannot record the session id: {error:#}");
        }
    }

    async fn end_row(&self, row: i64, outcome: store::Outcome) {
        if let Err(error) = with_store(&self.store, move |store| {
            store.end_step(row, now_unix(), outcome)
        })
        .await
        {
            tracing::error!("cannot record the end of a step: {error:#}");
        }
    }

    /// The issue as GitHub shows it now, trying three times.
    async fn read_issue(&self, ctx: &IssueCtx) -> anyhow::Result<Issue> {
        let mut tries = 0;
        loop {
            match self.read_issue_once(ctx).await {
                Ok(issue) => return Ok(issue),
                Err(error) if tries >= 2 => return Err(error),
                Err(error) => {
                    tries += 1;
                    let mut kill = ctx.kill.clone();
                    tokio::select! {
                        () = tokio::time::sleep(self.config.interval) => {}
                        () = kill.requested() => return Err(error),
                    }
                }
            }
        }
    }

    async fn read_issue_once(&self, ctx: &IssueCtx) -> anyhow::Result<Issue> {
        self.github
            .milestone_issues(&ctx.milestone)
            .await?
            .into_iter()
            .find(|issue| issue.number == ctx.number)
            .ok_or_else(|| anyhow::anyhow!("#{} is no longer in the milestone", ctx.number))
    }
}

/// The job that takes a picked issue, which has no open PR. One that ran before keeps its
/// branch; its session goes on when the owner stopped it or it stopped with a question.
fn start_job(
    issue: &Issue,
    base: Base,
    last: Option<&StepRecord>,
    session_id: impl Fn(&StepRecord) -> Option<String>,
) -> Job {
    let closed = issue
        .pull_requests
        .iter()
        .filter(|pr| pr.state == PrState::Closed)
        .map(|pr| pr.number)
        .max();
    let session = last.and_then(|step| {
        if let Some(session_id) = &step.talked_to {
            // Any other session needs to hear that a new PR is its task now.
            let on = step.step == Step::Implement && closed.is_none();
            return Some((session_id.clone(), on.then_some(TALKED_PROMPT)));
        }
        let prompt = match (step.step, step.outcome) {
            (Step::Implement, Some(store::Outcome::Stopped)) => ANSWERED_PROMPT,
            (Step::Implement, Some(store::Outcome::Killed) | None) if closed.is_none() => {
                STOPPED_PROMPT
            }
            _ => return None,
        };
        Some((session_id(step)?, Some(prompt)))
    });
    let note = match (closed, last) {
        (Some(pr), _) => Some(format!(
            "The owner closed PR #{pr} of an earlier run without merging it. Read on the PR \
             and the issue why, look at what the branch already holds, and open a new PR."
        )),
        (None, Some(_)) => Some(
            "An earlier run of this issue did not finish. Look at the \
             branch and the worktree first, and keep what is good."
                .to_owned(),
        ),
        (None, None) => None,
    };
    Job {
        issue: issue.clone(),
        branch: last
            .and_then(|step| step.branch.clone())
            .unwrap_or_else(|| worktree::branch_name(issue)),
        from: format!("origin/{}", base.branch()),
        base: Some(base),
        begin: Stage::Implement,
        row: None,
        claim: session.is_some(),
        session,
        note,
        handed_back: false,
        merges: None,
    }
}

/// The job that goes on with an issue whose open PR the owner handed back, at `step`.
fn continue_job(
    issue: &Issue,
    step: Step,
    last: Option<&StepRecord>,
    session_id: impl Fn(&StepRecord) -> Option<String>,
) -> Option<Job> {
    let talked = last.and_then(|last| last.talked_to.clone());
    let stopped = last
        .filter(|last| {
            last.step == step && matches!(last.outcome, Some(store::Outcome::Killed) | None)
        })
        .and_then(session_id)
        .map(|session_id| (session_id, Some(STOPPED_PROMPT)));
    let session = talked.map(|session_id| (session_id, None)).or(stopped);
    Some(Job {
        session,
        handed_back: true,
        claim: true,
        ..pr_job(issue, open_pr(issue)?, step.into())
    })
}

/// The job that updates an approved PR and merges it.
fn finish_job(issue: &Issue, pr: &PullRequest) -> Job {
    Job {
        claim: issue.assignees.is_empty(),
        merges: Some((pr.number, pr.head_commit.clone())),
        ..pr_job(issue, pr, Stage::Merge)
    }
}

fn pr_job(issue: &Issue, pr: &PullRequest, begin: Stage) -> Job {
    Job {
        issue: issue.clone(),
        branch: pr.head_branch.clone(),
        from: format!("origin/{}", pr.head_branch),
        base: None,
        begin,
        row: None,
        session: None,
        note: None,
        handed_back: false,
        claim: false,
        merges: None,
    }
}

/// How the job's first session begins: the one it goes on with, else a `fresh` one.
fn start_of(job: &Job, fresh: String) -> Start {
    match &job.session {
        Some((session_id, prompt)) => Start::Resume {
            session_id: session_id.clone(),
            prompt: match prompt {
                Some(prompt) => (*prompt).to_owned(),
                None => format!("{fresh}\n\n{TALKED_NOTE}"),
            },
            fresh,
        },
        None => Start::Fresh(fresh),
    }
}

/// Whether `step` came after `previous` in one run of the issue. A run's first step comes
/// after nothing, or after a run that ended.
fn follows(previous: &StepRecord, step: &StepRecord) -> bool {
    previous.outcome == Some(store::Outcome::Done)
        && match step.step {
            Step::Implement => false,
            Step::Review => previous.step == Step::Implement,
            Step::Ci => true,
        }
}

/// Whether the worktree on merged PR `pr`'s branch, if there is one, is the one that PR left
/// behind. A later PR or an open issue may use the same branch name again.
fn left_over(issues: &[Issue], log: &LastSteps, pr: &PullRequest) -> bool {
    let newer = issues
        .iter()
        .flat_map(|issue| &issue.pull_requests)
        .any(|other| other.head_branch == pr.head_branch && other.number > pr.number);
    let in_use = issues.iter().filter(|issue| issue.open).any(|issue| {
        log.get(&issue.number)
            .is_some_and(|step| step.branch.as_deref() == Some(pr.head_branch.as_str()))
    });
    !newer && !in_use
}

/// Where an open PR has to merge once the PR it was stacked on has merged: that one's base.
/// `None` for one on `main`, and while the branch below still has an open PR.
fn new_base<'a>(issues: &'a [Issue], pr: &PullRequest) -> Option<&'a str> {
    if pr.base_branch == picker::MAIN {
        return None;
    }
    let below: Vec<&PullRequest> = issues
        .iter()
        .flat_map(|issue| &issue.pull_requests)
        .filter(|other| other.head_branch == pr.base_branch)
        .collect();
    if below.iter().any(|other| other.state == PrState::Open) {
        return None;
    }
    below
        .into_iter()
        .find(|other| other.state == PrState::Merged)
        .map(|other| other.base_branch.as_str())
}

fn review_prompt(pr: u64, handed_back: bool) -> String {
    let mut prompt = format!("/{}:review {pr}", plugin::NAME);
    if handed_back {
        let _ = write!(prompt, "\n\n{HANDED_BACK_NOTE}");
    }
    prompt
}

fn fix_ci_prompt(pr: u64, handed_back: bool) -> String {
    let mut prompt = format!("/{}:fix-ci {pr}", plugin::NAME);
    if handed_back {
        let _ = write!(prompt, "\n\n{HANDED_BACK_FIX_NOTE}");
    }
    prompt
}

fn conflict_prompt(pr: u64) -> String {
    format!("/{}:fix-ci {pr}\n\n{CONFLICT_NOTE}", plugin::NAME)
}

/// What a session asked: its newest comment, without the mark sessions leave. They post from
/// the owner's account. Of the `new` comments since the session began, one without the mark
/// counts too, because a project's own implement prompt may not ask for it.
fn question_of(comments: &[CommentText], owner: &str, new: usize) -> Option<String> {
    let by_owner = |comment: &&CommentText| {
        let author = comment.author.as_deref();
        author.is_some_and(|login| login.eq_ignore_ascii_case(owner))
    };
    let since = &comments[comments.len().saturating_sub(new)..];
    let marked = |comment: &&CommentText| comment.body.contains(plugin::MARK);
    let asks = |comment: &&CommentText| {
        by_owner(comment) && !comment.body.trim_start().starts_with(DECIDED)
    };
    let asked = since
        .iter()
        .rev()
        .filter(asks)
        .find(marked)
        .or_else(|| since.iter().rev().find(asks))?;
    let text = asked.body.replace(plugin::MARK, "");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A step's session id: from the run log, else from its transcript.
fn session_id_of(data_dir: &Path, step: &StepRecord) -> Option<String> {
    let id = step.session_id.clone();
    id.or_else(|| session_id_in(&transcript_of(data_dir, step)))
}

fn transcript_of(data_dir: &Path, step: &StepRecord) -> PathBuf {
    runner::transcript_path(data_dir, step.issue, step_slug(step.step), step.attempt)
}

/// The session id a transcript reports, if it has one.
fn session_id_in(transcript: &Path) -> Option<String> {
    let text = std::fs::read_to_string(transcript).ok()?;
    let mut stream = StreamParser::default();
    for line in text.lines() {
        stream.line(line);
    }
    stream.session_id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::Relation;
    use crate::github::fake::{FakeGithub, Write, green_pr, issue};
    use crate::runner::fake::{FakeRunner, Script};
    use crate::store::Outcome as StepOutcome;
    use crate::worktree::fake::FakeWorkspace;

    fn start(milestone: &str) -> Command {
        Command::Start {
            milestone: Some(milestone.to_owned()),
        }
    }

    fn running_on(milestone: &str) -> DashboardState {
        let mut state = DashboardState::default();
        apply(&mut state, start(milestone)).unwrap();
        state
    }

    fn with_running_issue(mut state: DashboardState) -> DashboardState {
        state.running.push(running(7));
        state
    }

    fn running(number: u64) -> RunningIssue {
        RunningIssue {
            issue: issue_ref(number),
            step: Step::Implement,
            step_started_at: 0,
            transcript: None,
            waiting_for_limit_until: None,
        }
    }

    /// The worker takes issue `number` of M1.
    fn taken(number: u64) -> Event {
        Event::IssueStarted {
            issue: issue_ref(number),
            step: Step::Implement,
            at: 5,
            transcript: None,
            resumed: false,
        }
    }

    #[test]
    fn start_from_idle_runs_on_the_milestone() {
        let state = running_on(" M1 ");
        assert_eq!(state.run_state, RunState::Running);
        assert_eq!(state.queue(), ["M1"]);
    }

    #[test]
    fn start_rejects_an_empty_milestone() {
        let mut state = DashboardState::default();
        assert!(apply(&mut state, start("  ")).is_err());
        assert_eq!(state, DashboardState::default());
    }

    #[test]
    fn start_while_running_queues_another_milestone_and_rejects_the_same() {
        let mut state = running_on("M1");
        assert!(apply(&mut state, start("M1")).is_err());
        assert!(apply(&mut state, Command::Start { milestone: None }).is_err());
        apply(&mut state, start("M2")).unwrap();
        assert_eq!(state.queue(), ["M1", "M2"]);
        assert_eq!(state.run_state, RunState::Running);
    }

    #[test]
    fn start_without_a_milestone_needs_a_queue() {
        let mut state = DashboardState::default();
        let go = Command::Start { milestone: None };
        assert!(apply(&mut state, go.clone()).is_err());
        apply(&mut state, queue("M1")).unwrap();
        assert_eq!(state.run_state, RunState::Idle, "queueing starts nothing");
        apply(&mut state, go).unwrap();
        assert_eq!(state.run_state, RunState::Running);
    }

    fn queue(milestone: &str) -> Command {
        Command::Queue {
            milestone: milestone.to_owned(),
        }
    }

    fn unqueue(milestone: &str) -> Command {
        Command::Unqueue {
            milestone: milestone.to_owned(),
        }
    }

    #[test]
    fn the_queue_takes_each_milestone_once_and_keeps_the_owners_order() {
        let mut state = running_on("M1");
        apply(&mut state, queue("M2")).unwrap();
        apply(&mut state, queue(" M3 ")).unwrap();
        assert!(apply(&mut state, queue("M2")).is_err());
        assert!(apply(&mut state, queue(" ")).is_err());

        let to = |milestone: &str, to| Command::Move {
            milestone: milestone.to_owned(),
            to,
        };
        apply(&mut state, to("M3", 0)).unwrap();
        assert_eq!(state.queue(), ["M3", "M1", "M2"]);
        apply(&mut state, to("M3", 99)).unwrap();
        assert_eq!(state.queue(), ["M1", "M2", "M3"]);
        assert!(apply(&mut state, to("M9", 0)).is_err());
        assert!(apply(&mut state, unqueue("M9")).is_err());
    }

    #[test]
    fn a_running_issue_of_a_removed_milestone_finishes() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, queue("M2")).unwrap();
        apply(&mut state, unqueue("M1")).unwrap();
        assert_eq!(state.run_state, RunState::Running);
        assert!(state.runs(7));

        // With nothing left to go on with, the pipeline ends with its last issue.
        apply(&mut state, unqueue("M2")).unwrap();
        assert_eq!(state.run_state, RunState::Pausing);
        apply_event(&mut state, &mut 0, ended(7, Ending::Done));
        assert_eq!(state.run_state, RunState::Idle);

        let mut state = running_on("M1");
        apply(&mut state, unqueue("M1")).unwrap();
        assert_eq!(state.run_state, RunState::Idle, "at once when nothing runs");
    }

    #[test]
    fn a_removed_milestone_takes_githubs_flags_along() {
        let mut state = running_on("M1");
        state.needs_you = vec![flag(1, "alice")];
        apply_event(&mut state, &mut 0, ended(3, Ending::Failed("x".to_owned())));
        apply(&mut state, unqueue("M1")).unwrap();
        let kinds: Vec<NeedsYouKind> = state.needs_you.iter().map(|i| i.kind).collect();
        assert_eq!(kinds, [NeedsYouKind::Failed], "the driver's own stays");
    }

    #[test]
    fn issues_at_once_stay_within_the_limits() {
        let mut state = running_on("M1");
        for issues in [0, MAX_PARALLEL + 1] {
            assert!(apply(&mut state, Command::SetParallel { issues }).is_err());
        }
        assert_eq!(state.parallel, 1);
        apply(&mut state, Command::SetParallel { issues: 3 }).unwrap();
        assert_eq!(state.parallel, 3);
    }

    #[test]
    fn stopping_one_issue_leaves_the_others_running() {
        let mut state = with_running_issue(running_on("M1"));
        state.running.push(running(8));
        let stop = |issue| Command::Stop { issue: Some(issue) };
        apply(&mut state, stop(7)).unwrap();
        assert_eq!(state.run_state, RunState::Running);
        assert!(state.runs(8) && !state.runs(7));
        assert_eq!(state.needs_you[0].issue.number, 7);
        assert!(apply(&mut state, stop(7)).is_err(), "it runs no more");

        // The last one a pause waited for ends the pause.
        apply(&mut state, Command::Pause).unwrap();
        apply(&mut state, stop(8)).unwrap();
        assert_eq!(state.run_state, RunState::Paused);
    }

    #[test]
    fn stopping_everything_puts_every_running_issue_in_needs_you() {
        let mut state = with_running_issue(running_on("M1"));
        state.running.push(running(8));
        apply(&mut state, Command::Stop { issue: None }).unwrap();
        assert_eq!(state.run_state, RunState::Stopped);
        let stopped: Vec<u64> = state.needs_you.iter().map(|i| i.issue.number).collect();
        assert_eq!(stopped, [7, 8]);
    }

    #[test]
    fn a_pause_waits_for_every_running_issue() {
        let mut state = with_running_issue(running_on("M1"));
        state.running.push(running(8));
        apply(&mut state, Command::Pause).unwrap();
        apply_event(&mut state, &mut 0, ended(7, Ending::Done));
        assert_eq!(state.run_state, RunState::Pausing);
        apply_event(&mut state, &mut 0, ended(8, Ending::Done));
        assert_eq!(state.run_state, RunState::Paused);
    }

    #[test]
    fn two_failures_pause_once_the_other_issues_are_through() {
        let mut state = with_running_issue(running_on("M1"));
        state.running.extend([running(8), running(9)]);
        let mut failures = 0;
        for number in [7, 8] {
            let failed = Ending::Failed("x".to_owned());
            apply_event(&mut state, &mut failures, ended(number, failed));
        }
        assert_eq!(state.run_state, RunState::Pausing);
        assert!(state.runs(9));
        apply_event(&mut state, &mut failures, ended(9, Ending::Done));
        assert_eq!(state.run_state, RunState::Paused);
    }

    #[test]
    fn an_issue_taken_after_a_pause_does_not_run_unless_it_was_interrupted() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, Command::Pause).unwrap();
        apply_event(&mut state, &mut 0, taken(8));
        assert!(!state.runs(8));
        let resumed = Event::IssueStarted {
            issue: issue_ref(8),
            step: Step::Review,
            at: 5,
            transcript: None,
            resumed: true,
        };
        apply_event(&mut state, &mut 0, resumed.clone());
        assert!(state.runs(8));

        apply(&mut state, Command::Stop { issue: None }).unwrap();
        apply_event(&mut state, &mut 0, resumed);
        assert!(state.running.is_empty(), "a stop holds for it too");
    }

    #[test]
    fn each_milestone_has_its_own_read() {
        let mut state = running_on("M1");
        apply(&mut state, queue("M2")).unwrap();
        let of = |number, milestone: &str| IssueRef {
            milestone: Some(milestone.to_owned()),
            ..issue_ref(number)
        };
        let ready = |issue: IssueRef| Groups {
            needs_you: vec![NeedsYouItem {
                issue: issue.clone(),
                ..flag(issue.number, "alice")
            }],
            ready_next: vec![issue],
            ..Groups::default()
        };
        let both = Read {
            milestones: vec![
                ("M1".to_owned(), Ok(ready(of(1, "M1")))),
                ("M2".to_owned(), Ok(ready(of(2, "M2")))),
            ],
            at: 1,
            epoch: 0,
        };
        apply_read(&mut state, both);
        assert_eq!(state.needs_you.len(), 2);

        // M2 fails: it keeps its groups and its flags while M1 goes on.
        let one = Read {
            milestones: vec![
                ("M1".to_owned(), Ok(Groups::default())),
                ("M2".to_owned(), Err("502".to_owned())),
            ],
            at: 2,
            epoch: 0,
        };
        apply_read(&mut state, one);
        assert!(state.milestones[0].ready_next.is_empty());
        assert_eq!(state.milestones[1].ready_next, [of(2, "M2")]);
        assert_eq!(state.milestones[1].github_error.as_deref(), Some("502"));
        assert_eq!(state.milestones[1].synced_at, Some(1));
        let flagged: Vec<u64> = state.needs_you.iter().map(|i| i.issue.number).collect();
        assert_eq!(flagged, [2]);
    }

    #[test]
    fn pause_without_a_running_issue_pauses_at_once() {
        let mut state = running_on("M1");
        apply(&mut state, Command::Pause).unwrap();
        assert_eq!(state.run_state, RunState::Paused);
    }

    #[test]
    fn pause_with_a_running_issue_lets_it_finish() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, Command::Pause).unwrap();
        assert_eq!(state.run_state, RunState::Pausing);
        assert!(state.running.len() == 1);
    }

    #[test]
    fn pause_while_idle_is_rejected() {
        let mut state = DashboardState::default();
        assert!(apply(&mut state, Command::Pause).is_err());
    }

    #[test]
    fn stop_moves_the_running_issue_to_needs_you() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, Command::Stop { issue: None }).unwrap();
        assert_eq!(state.run_state, RunState::Stopped);
        assert!(state.running.is_empty());
        assert_eq!(state.needs_you.len(), 1);
        assert_eq!(state.needs_you[0].issue.number, 7);
    }

    #[test]
    fn start_after_stop_runs_again() {
        let mut state = running_on("M1");
        apply(&mut state, Command::Stop { issue: None }).unwrap();
        apply(&mut state, start("M1")).unwrap();
        assert_eq!(state.run_state, RunState::Running);
    }

    fn issue_ref(number: u64) -> IssueRef {
        IssueRef {
            milestone: Some("M1".to_owned()),
            ..IssueRef::new(
                number,
                "t",
                format!("https://github.com/o/r/issues/{number}"),
            )
        }
    }

    fn flag(number: u64, login: &str) -> NeedsYouItem {
        NeedsYouItem {
            issue: issue_ref(number),
            kind: NeedsYouKind::Comment,
            reason: format!("comment from {login}"),
            question: None,
        }
    }

    fn good_read(milestone: &str, groups: Groups, at: u64) -> Read {
        Read {
            milestones: vec![(milestone.to_owned(), Ok(groups))],
            at,
            epoch: 0,
        }
    }

    #[test]
    fn a_read_publishes_the_groups() {
        let mut state = running_on("M1");
        let groups = Groups {
            ready_next: vec![issue_ref(1)],
            waiting_for_merge: vec![issue_ref(2)],
            blocked: vec![issue_ref(3)],
            done: vec![issue_ref(4)],
            needs_you: vec![flag(1, "alice")],
            not_queued: vec![issue_ref(5)],
            asking: Vec::new(),
            open: Vec::new(),
            hand_back: Vec::new(),
        };
        assert!(apply_read(&mut state, good_read("M1", groups.clone(), 50)));
        assert_eq!(state.milestones[0].ready_next, groups.ready_next);
        assert_eq!(
            state.milestones[0].waiting_for_merge,
            groups.waiting_for_merge
        );
        assert_eq!(state.milestones[0].blocked, groups.blocked);
        assert_eq!(state.milestones[0].done, groups.done);
        assert_eq!(state.needs_you, groups.needs_you);
        assert_eq!(state.milestones[0].not_queued, groups.not_queued);
        assert_eq!(state.milestones[0].synced_at, Some(50));
    }

    #[test]
    fn a_read_replaces_githubs_flags_and_keeps_the_drivers_own() {
        let mut state = with_running_issue(running_on("M1"));
        let first = Groups {
            needs_you: vec![flag(1, "alice")],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M1", first, 1));
        apply(&mut state, Command::Stop { issue: None }).unwrap();
        assert_eq!(state.needs_you.len(), 2);

        let second = Groups {
            needs_you: vec![flag(2, "bob")],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M1", second, 2));
        let reasons: Vec<&str> = state.needs_you.iter().map(|i| i.reason.as_str()).collect();
        assert_eq!(reasons, ["stopped by the owner", "comment from bob"]);
    }

    #[test]
    fn a_read_of_another_milestone_is_dropped() {
        let mut state = running_on("M2");
        let before = state.clone();
        let groups = Groups {
            ready_next: vec![issue_ref(1)],
            ..Groups::default()
        };
        assert!(!apply_read(&mut state, good_read("M1", groups, 1)));
        assert_eq!(state, before);
    }

    #[test]
    fn a_failed_read_keeps_the_last_groups_until_a_good_one() {
        let mut state = running_on("M1");
        let groups = Groups {
            ready_next: vec![issue_ref(1)],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M1", groups.clone(), 1));

        let failed = Read {
            milestones: vec![("M1".to_owned(), Err("GitHub answered 502".to_owned()))],
            at: 2,
            epoch: 0,
        };
        assert!(apply_read(&mut state, failed.clone()));
        assert_eq!(
            state.milestones[0].github_error.as_deref(),
            Some("GitHub answered 502")
        );
        assert_eq!(state.milestones[0].ready_next, groups.ready_next);
        assert_eq!(state.milestones[0].synced_at, Some(1));
        assert!(
            !apply_read(&mut state, failed),
            "the same error again changes nothing"
        );

        apply_read(&mut state, good_read("M1", groups, 3));
        assert_eq!(state.milestones[0].github_error, None);
        assert_eq!(state.milestones[0].synced_at, Some(3));
    }

    fn test_config() -> DriverConfig {
        DriverConfig {
            owner: "owner".to_owned(),
            interval: Duration::from_millis(20),
            step_timeout: Duration::from_secs(60),
            plugin_dir: PathBuf::from("plugin"),
            data_dir: PathBuf::from("data"),
            no_checks_grace: Duration::from_millis(100),
            no_auto_merge_labels: vec!["needs-gpu".to_owned()],
            merge_method: MergeMethod::Squash,
            implement: crate::config::DEFAULT_IMPLEMENT.to_owned(),
            max_waiting_prs: 0,
        }
    }

    fn spawn_with(github: FakeGithub) -> (Handle, Arc<FakeGithub>) {
        let github = Arc::new(github);
        (
            spawn(
                DashboardState::default(),
                Store::open_in_memory().unwrap(),
                Arc::clone(&github),
                Arc::new(FakeRunner::default()),
                Arc::new(FakeWorkspace::default()),
                test_config(),
            ),
            github,
        )
    }

    /// Starts the driver on the run log `name`, a shared in-memory database, as `serve`
    /// does at startup. Opening it again with the same name is a restart.
    async fn start_on(name: &str, github: FakeGithub) -> Handle {
        super::start(
            Store::open_shared_memory(name).unwrap(),
            Arc::new(github),
            Arc::new(FakeRunner::default()),
            Arc::new(FakeWorkspace::default()),
            test_config(),
        )
        .await
        .unwrap()
    }

    async fn wait_until(driver: &Handle, done: impl FnMut(&DashboardState) -> bool) {
        let mut changes = driver.subscribe();
        tokio::time::timeout(Duration::from_secs(5), changes.wait_for(done))
            .await
            .expect("timed out waiting for the state")
            .unwrap();
    }

    #[tokio::test]
    async fn the_driver_reads_the_launched_milestone_and_polls_again() {
        let mut blocked = issue(2, "owner");
        blocked.blocked_by = vec![Relation {
            number: 1,
            open: true,
        }];
        // Neither is ready, so the worker leaves them where the read puts them.
        let idea = |number| {
            let mut idea = issue(number, "owner");
            idea.labels = vec![picker::IDEA.to_owned()];
            idea
        };
        let (driver, github) = spawn_with(FakeGithub::with("M1", vec![idea(1), blocked]));
        assert!(driver.state().milestones.is_empty(), "nothing is queued");

        driver.send(start("M1")).await.unwrap();
        wait_until(&driver, |state| state.milestones[0].synced_at.is_some()).await;
        let state = driver.state();
        assert_eq!(state.milestones[0].not_queued[0].number, 1);
        assert_eq!(state.milestones[0].blocked[0].number, 2);

        let mut closed = issue(1, "owner");
        closed.open = false;
        github.set("M1", vec![closed, idea(2)]);
        wait_until(&driver, |state| state.milestones[0].done.len() == 1).await;
        assert_eq!(driver.state().milestones[0].not_queued[0].number, 2);
    }

    #[tokio::test]
    async fn a_failed_read_shows_on_the_dashboard() {
        let (driver, _github) = spawn_with(FakeGithub::default());
        driver.send(start("nope")).await.unwrap();
        wait_until(&driver, |state| state.milestones[0].github_error.is_some()).await;
        assert!(
            driver.state().milestones[0]
                .github_error
                .as_ref()
                .unwrap()
                .contains("nope")
        );
    }

    #[tokio::test]
    async fn handle_applies_commands_and_publishes_the_state() {
        let (driver, _github) = spawn_with(FakeGithub::default());
        let mut changes = driver.subscribe();
        driver.send(start("M1")).await.unwrap();
        changes.changed().await.unwrap();
        assert_eq!(changes.borrow().run_state, RunState::Running);
        assert_eq!(
            driver.send(Command::Pause).await,
            Ok(()),
            "pause is accepted while running"
        );
        assert!(matches!(
            driver.send(Command::Pause).await,
            Err(CommandError::Rejected(_))
        ));
    }

    #[tokio::test]
    async fn a_restart_shows_the_same_milestone_and_run_state() {
        let name = "pipeline-restart";
        let before = start_on(name, FakeGithub::with("v0.1", Vec::new())).await;
        before.send(start("v0.1")).await.unwrap();
        before.send(Command::Pause).await.unwrap();

        let after = start_on(name, FakeGithub::default()).await;
        assert_eq!(after.state().queue(), ["v0.1"]);
        assert_eq!(after.state().run_state, RunState::Paused);
    }

    #[tokio::test]
    async fn the_stopped_issue_survives_a_restart() {
        let name = "pipeline-stop-restart";
        let initial = with_running_issue(running_on("M1"));
        let mut store = Store::open_shared_memory(name).unwrap();
        store.save_state(&initial).unwrap();
        let before = spawn(
            initial,
            store,
            Arc::new(FakeGithub::default()),
            Arc::new(FakeRunner::default()),
            Arc::new(FakeWorkspace::default()),
            test_config(),
        );
        before.send(Command::Stop { issue: None }).await.unwrap();

        let after = start_on(name, FakeGithub::default()).await;
        let state = after.state();
        assert_eq!(state.run_state, RunState::Stopped);
        assert_eq!(state.needs_you.len(), 1);
        assert_eq!(state.needs_you[0].issue.number, 7);
        assert_eq!(state.needs_you[0].reason, "stopped by the owner");
    }

    #[tokio::test]
    async fn githubs_flags_are_not_written_to_the_run_log() {
        let name = "pipeline-flags";
        let mut commented = issue(1, "owner");
        commented.comment_authors = vec!["mallory".to_owned()];
        // Flagged, but never picked: the worker has nothing to run.
        commented.labels = vec!["idea".to_owned()];
        let before = start_on(name, FakeGithub::with("M1", vec![commented])).await;
        before.send(start("M1")).await.unwrap();
        wait_until(&before, |state| !state.needs_you.is_empty()).await;
        before.send(Command::Pause).await.unwrap();

        let reloaded = Store::open_shared_memory(name).unwrap();
        let saved = reloaded.load_state().unwrap();
        assert_eq!(saved.run_state, RunState::Paused);
        assert!(saved.needs_you.is_empty(), "the next read brings them back");
    }

    #[tokio::test]
    async fn a_rejected_command_writes_nothing() {
        let name = "pipeline-rejected";
        let driver = start_on(name, FakeGithub::default()).await;
        assert!(driver.send(Command::Pause).await.is_err());
        let reloaded = Store::open_shared_memory(name).unwrap();
        assert_eq!(reloaded.load_state().unwrap(), DashboardState::default());
    }

    // Pure rules of the per-issue steps.

    fn ended(number: u64, ending: Ending) -> Event {
        Event::IssueEnded {
            issue: issue_ref(number),
            ending,
        }
    }

    #[test]
    fn a_green_pr_resets_the_failure_count_and_a_question_leaves_it() {
        let mut state = running_on("M1");
        let mut failures = 1;
        apply_event(&mut state, &mut failures, ended(1, Ending::Stopped(None)));
        assert_eq!(failures, 1);
        assert_eq!(state.needs_you[0].reason, STOPPED_WITH_QUESTION);
        apply_event(&mut state, &mut failures, ended(2, Ending::Done));
        assert_eq!(failures, 0);
        assert_eq!(
            state.needs_you.len(),
            1,
            "a green PR needs nothing from the driver"
        );
        assert_eq!(state.run_state, RunState::Running);
    }

    #[test]
    fn the_second_failure_in_a_row_pauses_and_starts_the_count_again() {
        let mut state = running_on("M1");
        let mut failures = 0;
        apply_event(
            &mut state,
            &mut failures,
            ended(1, Ending::Failed("a".to_owned())),
        );
        assert_eq!((state.run_state, failures), (RunState::Running, 1));
        apply_event(
            &mut state,
            &mut failures,
            ended(2, Ending::Failed("b".to_owned())),
        );
        assert_eq!((state.run_state, failures), (RunState::Paused, 0));
        let reasons: Vec<&str> = state.needs_you.iter().map(|i| i.reason.as_str()).collect();
        assert_eq!(reasons, ["a", "b", PAUSED_AFTER_FAILURES]);
    }

    #[test]
    fn an_issue_ending_while_pausing_pauses() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, Command::Pause).unwrap();
        apply_event(&mut state, &mut 0, ended(7, Ending::Done));
        assert_eq!(state.run_state, RunState::Paused);
        assert!(state.running.is_empty());
    }

    #[test]
    fn a_killed_issue_is_in_needs_you_once() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, Command::Stop { issue: None }).unwrap();
        apply_event(&mut state, &mut 0, ended(7, Ending::Killed));
        assert_eq!(state.needs_you.len(), 1);
        // One killed before it showed as running gets its item from the event.
        apply_event(&mut state, &mut 0, ended(8, Ending::Killed));
        assert_eq!(state.needs_you.len(), 2);
        assert_eq!(state.needs_you[1].reason, STOPPED_BY_OWNER);
    }

    #[test]
    fn a_step_reported_after_stop_does_not_show_as_running() {
        let mut state = running_on("M1");
        apply(&mut state, Command::Stop { issue: None }).unwrap();
        let started = Event::StepStarted {
            issue: issue_ref(1),
            step: Step::Review,
            at: 5,
            transcript: None,
        };
        apply_event(&mut state, &mut 0, started.clone());
        assert!(state.running.is_empty());

        let mut state = running_on("M1");
        apply_event(&mut state, &mut 0, taken(1));
        apply_event(&mut state, &mut 0, started);
        let limited = |issue| Event::WaitingForLimit { issue, until: 99 };
        apply_event(&mut state, &mut 0, limited(2));
        assert_eq!(state.running[0].waiting_for_limit_until, None, "another's");
        apply_event(&mut state, &mut 0, limited(1));
        let running = &state.running[0];
        assert_eq!((running.step, running.step_started_at), (Step::Review, 5));
        assert_eq!(running.waiting_for_limit_until, Some(99));
    }

    #[test]
    fn start_takes_back_a_pause_that_has_not_come_yet() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, Command::Pause).unwrap();
        apply(&mut state, start("M1")).unwrap();
        assert_eq!(state.run_state, RunState::Running);
        assert!(state.running.len() == 1);
    }

    #[test]
    fn start_clears_the_pause_after_failures() {
        let mut state = running_on("M1");
        for number in [1, 2] {
            apply_event(
                &mut state,
                &mut 1,
                ended(number, Ending::Failed("x".to_owned())),
            );
        }
        assert_eq!(state.run_state, RunState::Paused);
        apply(&mut state, start("M1")).unwrap();
        let kinds: Vec<NeedsYouKind> = state.needs_you.iter().map(|i| i.kind).collect();
        assert!(!kinds.contains(&NeedsYouKind::Paused), "{kinds:?}");
        assert!(kinds.contains(&NeedsYouKind::Failed), "{kinds:?}");
    }

    #[test]
    fn an_item_can_be_dismissed_but_not_a_comment_github_shows() {
        let mut state = running_on("M1");
        apply_event(&mut state, &mut 0, ended(3, Ending::Failed("x".to_owned())));
        state.needs_you.push(flag(3, "alice"));
        let dismiss = |kind| Command::Dismiss { issue: 3, kind };
        assert!(apply(&mut state, dismiss(NeedsYouKind::Comment)).is_err());
        apply(&mut state, dismiss(NeedsYouKind::Failed)).unwrap();
        assert_eq!(state.needs_you, [flag(3, "alice")]);
        assert!(apply(&mut state, dismiss(NeedsYouKind::Failed)).is_err());
    }

    #[test]
    fn the_running_issue_shows_under_running_now_only() {
        let mut state = running_on("M1");
        let groups = Groups {
            ready_next: vec![issue_ref(7), issue_ref(8)],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M1", groups.clone(), 1));
        apply_event(&mut state, &mut 0, taken(7));
        assert_eq!(state.milestones[0].ready_next, [issue_ref(8)], "at once");

        for groups in [
            groups,
            Groups {
                waiting_for_merge: vec![issue_ref(7)],
                ..Groups::default()
            },
            Groups {
                not_queued: vec![issue_ref(7)],
                ..Groups::default()
            },
        ] {
            apply_read(&mut state, good_read("M1", groups, 2));
            let listed = [
                &state.milestones[0].ready_next,
                &state.milestones[0].waiting_for_merge,
                &state.milestones[0].not_queued,
            ];
            assert!(
                listed
                    .iter()
                    .all(|group| group.iter().all(|i| i.number != 7)),
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_stopped_item_goes_when_the_issue_closes_or_runs_again() {
        let mut stopped = with_running_issue(running_on("M1"));
        apply(&mut stopped, Command::Stop { issue: None }).unwrap();
        apply(&mut stopped, start("M1")).unwrap();
        assert_eq!(stopped.needs_you.len(), 1);

        let open = Groups {
            not_queued: vec![issue_ref(7)],
            ..Groups::default()
        };
        let mut state = stopped.clone();
        apply_read(&mut state, good_read("M1", open, 1));
        assert_eq!(state.needs_you.len(), 1, "still open, still stopped");
        assert!(state.milestones[0].not_queued.is_empty(), "listed once");

        let closed = Groups {
            done: vec![issue_ref(7)],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M1", closed, 2));
        assert!(state.needs_you.is_empty());

        apply_event(&mut stopped, &mut 0, taken(7));
        assert!(stopped.needs_you.is_empty());
    }

    #[test]
    fn a_question_goes_once_needs_design_is_removed() {
        let mut state = running_on("M1");
        apply_event(&mut state, &mut 0, ended(7, Ending::Stopped(None)));
        let asking = Groups {
            blocked: vec![issue_ref(7)],
            asking: vec![7],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M1", asking, 1));
        assert_eq!(state.needs_you.len(), 1);
        let answered = Groups {
            ready_next: vec![issue_ref(7)],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M1", answered, 2));
        assert!(state.needs_you.is_empty());
    }

    #[test]
    fn a_hold_outlasts_a_pause_until_a_pr_is_gone_and_ends_with_the_next_issue() {
        let hold = Event::Holds(vec![(
            "M1".to_owned(),
            ReviewHold {
                waiting: 3,
                limit: 3,
            },
        )]);
        let mut held = running_on("M1");
        apply_event(&mut held, &mut 0, hold);
        assert!(held.milestones[0].hold.is_some());

        let mut paused = held.clone();
        apply(&mut paused, Command::Pause).unwrap();
        apply_event(&mut paused, &mut 0, Event::Holds(Vec::new()));
        let waiting = |prs: u64| Groups {
            waiting_for_merge: (1..=prs).map(issue_ref).collect(),
            ..Groups::default()
        };
        apply_read(&mut paused, good_read("M1", waiting(3), 1));
        assert!(paused.milestones[0].hold.is_some());
        apply_read(&mut paused, good_read("M1", waiting(2), 2));
        assert_eq!(paused.milestones[0].hold, None);

        apply_event(&mut held, &mut 0, taken(7));
        assert_eq!(held.milestones[0].hold, None);
    }

    fn record(id: i64, step: Step, outcome: Option<StepOutcome>) -> StepRecord {
        StepRecord {
            id,
            issue: 1,
            step,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: Some("feat/recorded".to_owned()),
            started_at: 1,
            ended_at: None,
            outcome,
            talked_to: None,
        }
    }

    #[test]
    fn a_ci_round_counts_only_its_own_fix_ci_sessions() {
        let fixed = |id| StepRecord {
            session_id: Some("s".to_owned()),
            ..record(id, Step::Ci, Some(StepOutcome::Done))
        };
        let waiting = |id| record(id, Step::Ci, None);
        let failed = record(3, Step::Ci, Some(StepOutcome::Failed));
        let green = record(3, Step::Ci, Some(StepOutcome::Done));
        for (steps, waits) in [
            (vec![waiting(1)], 1),
            (vec![fixed(1), fixed(2), waiting(4)], 3),
            // Handed back after a failure, or updated after green CI: a new round.
            (vec![fixed(1), fixed(2), failed, waiting(4)], 1),
            (vec![fixed(1), fixed(2), green, waiting(4)], 1),
            (
                vec![
                    fixed(1),
                    record(2, Step::Review, Some(StepOutcome::Done)),
                    waiting(4),
                ],
                1,
            ),
        ] {
            assert_eq!(ci_waits(&steps, steps.last().unwrap().id), waits);
        }
    }

    #[test]
    fn a_restart_goes_on_only_with_an_issue_that_had_not_ended() {
        let running = running_on("M1");
        let done = Some(StepOutcome::Done);
        for (step, outcome, goes_on) in [
            (Step::Review, None, true),
            (Step::Implement, done, true),
            (Step::Review, done, true),
            (Step::Ci, done, false),
            (Step::Implement, Some(StepOutcome::Stopped), false),
            (Step::Ci, Some(StepOutcome::Failed), false),
        ] {
            let step = record(1, step, outcome);
            assert_eq!(
                to_resume(&running, Some(step.clone())).is_some(),
                goes_on,
                "{step:?}"
            );
        }
        let fix_pushed = StepRecord {
            session_id: Some("s".to_owned()),
            ..record(1, Step::Ci, done)
        };
        assert!(to_resume(&running, Some(fix_pushed)).is_some());

        let review = record(1, Step::Review, None);
        let mut stopped = with_running_issue(running.clone());
        apply(&mut stopped, Command::Stop { issue: None }).unwrap();
        let killed = StepRecord {
            issue: 7,
            ..review.clone()
        };
        assert!(to_resume(&stopped, Some(killed)).is_none());
        // Paused before the last restart had gone on with it: the next Start does.
        let mut paused = running.clone();
        apply(&mut paused, Command::Pause).unwrap();
        assert!(to_resume(&paused, Some(review)).is_some());
        assert!(to_resume(&paused, Some(record(1, Step::Review, done))).is_some());
        // It ended as failed right after its implement step, with no step after it.
        let mut failed = running.clone();
        apply_event(
            &mut failed,
            &mut 0,
            ended(1, Ending::Failed("no open PR".to_owned())),
        );
        assert!(to_resume(&failed, Some(record(1, Step::Implement, done))).is_none());
        assert!(to_resume(&running, None).is_none());
    }

    #[test]
    fn a_picked_issue_goes_on_with_its_session_unless_it_failed_or_its_pr_was_closed() {
        let session = |_: &StepRecord| Some("s1".to_owned());
        let plain = issue(1, "owner");
        let mut closed = issue(1, "owner");
        let mut pr = green_pr(9);
        pr.state = PrState::Closed;
        closed.pull_requests = vec![pr];
        let start = |issue: &Issue, outcome| {
            let last = record(1, Step::Implement, outcome);
            start_job(issue, Base::Main, Some(&last), session)
        };

        let stopped = start(&plain, Some(StepOutcome::Killed));
        assert_eq!(
            stopped.session,
            Some(("s1".to_owned(), Some(STOPPED_PROMPT)))
        );
        assert_eq!(stopped.branch, "feat/recorded");
        assert!(stopped.claim, "no fresh session claims it");
        let answered = start(&plain, Some(StepOutcome::Stopped));
        assert_eq!(
            answered.session,
            Some(("s1".to_owned(), Some(ANSWERED_PROMPT)))
        );

        let failed = start(&plain, Some(StepOutcome::Failed));
        assert_eq!(failed.session, None);
        assert!(failed.note.unwrap().contains("earlier run"));
        let closed = start(&closed, Some(StepOutcome::Killed));
        assert_eq!(closed.session, None);
        assert!(closed.note.unwrap().contains("closed PR #9"));

        let new = start_job(&plain, Base::Main, None, session);
        assert_eq!((new.session, new.note, new.claim), (None, None, false));
        assert_eq!(new.branch, "issue/1-issue-1");
    }

    #[test]
    fn a_stacked_pr_moves_to_the_base_of_the_one_that_merged() {
        let mut below = issue(1, "owner");
        let mut pr = green_pr(101);
        pr.head_branch = "feat/one".to_owned();
        below.pull_requests = vec![pr];
        let mut stacked = green_pr(102);
        stacked.base_branch = "feat/one".to_owned();
        assert_eq!(new_base(std::slice::from_ref(&below), &stacked), None);
        below.pull_requests[0].state = PrState::Closed;
        assert_eq!(new_base(std::slice::from_ref(&below), &stacked), None);
        below.pull_requests[0].state = PrState::Merged;
        assert_eq!(new_base(&[below], &stacked), Some("main"));
        assert_eq!(new_base(&[], &green_pr(1)), None);
    }

    #[test]
    fn implement_outcomes_come_from_github() {
        let mut done = issue(1, "owner");
        done.assignees = vec!["owner".to_owned()];
        done.pull_requests = vec![green_pr(9)];
        assert_eq!(implement_outcome(0, &done), StepOutcome::Done);

        let mut stopped = issue(1, "owner");
        stopped.comment_count = 3;
        assert_eq!(implement_outcome(2, &stopped), StepOutcome::Stopped);
        // The label says so too, for a question that went into an earlier comment.
        let mut labelled = stopped.clone();
        labelled.labels = vec![picker::NEEDS_DESIGN.to_owned()];
        assert_eq!(implement_outcome(3, &labelled), StepOutcome::Stopped);

        // No new comment, or still assigned, or only a closed PR: failed.
        assert_eq!(implement_outcome(3, &stopped), StepOutcome::Failed);
        let mut assigned = stopped.clone();
        assigned.assignees = vec!["owner".to_owned()];
        assert_eq!(implement_outcome(2, &assigned), StepOutcome::Failed);
        let mut closed_pr = issue(1, "owner");
        let mut pr = green_pr(9);
        pr.state = PrState::Closed;
        closed_pr.pull_requests = vec![pr];
        assert_eq!(implement_outcome(0, &closed_pr), StepOutcome::Failed);
    }

    // The merge gate: each condition alone.

    fn never() -> Vec<String> {
        vec!["needs-gpu".to_owned()]
    }

    /// An `auto-merge` issue whose PR passes every condition of the gate.
    fn approved() -> (Issue, PullRequest) {
        let mut approved = issue(1, "owner");
        approved.labels = vec![picker::AUTO_MERGE.to_owned()];
        approved.comment_authors = vec!["owner".to_owned()];
        approved.comment_count = 1;
        let pr = green_pr(9);
        approved.pull_requests = vec![pr.clone()];
        (approved, pr)
    }

    fn gate(issue: &Issue, pr: &PullRequest) -> MergeDecision {
        merge_gate(issue, pr, "Owner", &never())
    }

    fn waits(decision: MergeDecision, why: &str) {
        match decision {
            MergeDecision::Wait(reason) => assert!(reason.contains(why), "{reason:?} vs {why:?}"),
            other => panic!("expected a wait for {why:?}, got {other:?}"),
        }
    }

    #[test]
    fn the_gate_merges_when_every_condition_holds() {
        let (issue, pr) = approved();
        assert_eq!(gate(&issue, &pr), MergeDecision::Merge);
        let mut hooks = pr.clone();
        hooks.merge_state = MergeState::HasHooks;
        assert_eq!(gate(&issue, &hooks), MergeDecision::Merge);
    }

    #[test]
    fn the_gate_waits_without_the_auto_merge_label() {
        let (mut issue, pr) = approved();
        issue.labels.clear();
        waits(gate(&issue, &pr), "no auto-merge label");
    }

    #[test]
    fn the_gate_waits_on_a_never_auto_merge_label() {
        let (mut issue, pr) = approved();
        issue.labels.push("Needs-GPU".to_owned());
        waits(gate(&issue, &pr), "never auto-merges");
        // Not built in: without the config's list the label means nothing to the gate.
        assert_eq!(merge_gate(&issue, &pr, "owner", &[]), MergeDecision::Merge);
    }

    #[test]
    fn the_gate_waits_on_a_comment_from_anyone_but_the_owner() {
        let (mut issue, pr) = approved();
        issue.comment_authors.push("mallory".to_owned());
        issue.comment_count += 1;
        waits(gate(&issue, &pr), "comment from mallory");
    }

    #[test]
    fn the_gate_waits_when_it_cannot_read_every_comment() {
        let (mut issue, pr) = approved();
        issue.comment_count = 101;
        waits(gate(&issue, &pr), "more comments");
    }

    #[test]
    fn the_gate_waits_on_unresolved_review_threads() {
        let (issue, mut pr) = approved();
        pr.unresolved_threads = 1;
        pr.resolved_threads = 4;
        waits(gate(&issue, &pr), "1 unresolved review thread");
    }

    #[test]
    fn the_gate_waits_unless_ci_is_green_on_the_head_commit() {
        for ci in [CiStatus::None, CiStatus::Pending, CiStatus::Failure] {
            let (issue, mut pr) = approved();
            pr.ci = ci;
            waits(gate(&issue, &pr), "CI is not green");
        }
    }

    #[test]
    fn the_gate_waits_on_a_pr_by_anyone_but_the_owner() {
        let (issue, mut pr) = approved();
        pr.author = Some("mallory".to_owned());
        waits(gate(&issue, &pr), "by mallory");
        pr.author = None;
        waits(gate(&issue, &pr), "deleted account");
    }

    #[test]
    fn the_gate_waits_on_a_pr_that_is_not_open_ready_or_into_main() {
        let (issue, pr) = approved();
        let mut merged = pr.clone();
        merged.state = PrState::Merged;
        waits(gate(&issue, &merged), "merged");
        let mut closed = pr.clone();
        closed.state = PrState::Closed;
        waits(gate(&issue, &closed), "closed");
        let mut draft = pr.clone();
        draft.draft = true;
        waits(gate(&issue, &draft), "draft");
        let mut stacked = pr.clone();
        stacked.base_branch = "feat/one".to_owned();
        waits(gate(&issue, &stacked), "stacked on feat/one");
    }

    #[test]
    fn the_gate_never_merges_a_pr_github_does_not_report_mergeable() {
        for (state, why) in [
            (MergeState::Blocked, "blocks the merge"),
            (MergeState::Unstable, "failing checks"),
            (MergeState::Draft, "draft"),
        ] {
            let (issue, mut pr) = approved();
            pr.merge_state = state;
            waits(gate(&issue, &pr), why);
        }
        let (issue, mut pr) = approved();
        pr.merge_state = MergeState::Unknown;
        assert_eq!(gate(&issue, &pr), MergeDecision::Undecided);
        // A comparison that failed says nothing about the PR either.
        pr.merge_state = MergeState::Clean;
        pr.behind = None;
        assert_eq!(gate(&issue, &pr), MergeDecision::Undecided);
    }

    #[test]
    fn the_gate_updates_a_pr_behind_main_first() {
        let (issue, mut pr) = approved();
        pr.merge_state = MergeState::Behind;
        assert_eq!(gate(&issue, &pr), MergeDecision::UpdateBranch);
        // Without strict branch protection GitHub calls such a PR clean, or has not decided.
        for state in [
            MergeState::Clean,
            MergeState::HasHooks,
            MergeState::Unknown,
            MergeState::Unstable,
        ] {
            pr.merge_state = state;
            pr.behind = Some(1);
            assert_eq!(gate(&issue, &pr), MergeDecision::UpdateBranch, "{state:?}");
        }
        pr.merge_state = MergeState::Clean;
        pr.behind = Some(0);
        assert_eq!(gate(&issue, &pr), MergeDecision::Merge);
        // An update cannot help a PR in conflict.
        pr.merge_state = MergeState::Dirty;
        pr.behind = Some(1);
        assert_eq!(gate(&issue, &pr), MergeDecision::Conflict);
        // GitHub runs no checks on it, so none may have reported.
        pr.ci = CiStatus::None;
        assert_eq!(gate(&issue, &pr), MergeDecision::Conflict);
        pr.ci = CiStatus::Pending;
        waits(gate(&issue, &pr), "CI is not green");
    }

    #[test]
    fn a_kept_worktree_is_in_needs_you_once() {
        let mut state = running_on("M1");
        let mut failures = 1;
        for _ in 0..2 {
            apply_event(
                &mut state,
                &mut failures,
                Event::WorktreeKept {
                    issue: issue_ref(3),
                    reason: "the worktree has uncommitted changes".to_owned(),
                },
            );
        }
        assert_eq!(state.needs_you.len(), 1);
        assert_eq!(
            state.needs_you[0].reason,
            "worktree kept after the merge: the worktree has uncommitted changes"
        );
        assert_eq!(failures, 1, "not a failure");
        assert_eq!(state.run_state, RunState::Running);
    }

    #[test]
    fn an_update_branch_that_moves_nothing_fails() {
        assert!(matches!(ci_next(CiWait::Stale, 1), CiNext::Fail(_)));
    }

    #[test]
    fn red_ci_gets_three_fix_attempts() {
        let red = || CiWait::Red {
            head: "h".to_owned(),
        };
        for attempt in 1..=MAX_FIX_CI {
            assert_eq!(
                ci_next(red(), attempt),
                CiNext::Fix {
                    head: "h".to_owned()
                }
            );
        }
        assert!(matches!(ci_next(red(), MAX_FIX_CI + 1), CiNext::Fail(_)));
        for done in [CiWait::Green, CiWait::NoChecks, CiWait::Merged] {
            assert_eq!(ci_next(done, 9), CiNext::Done);
        }
        assert!(matches!(ci_next(CiWait::Closed, 1), CiNext::Fail(_)));
        assert_eq!(ci_next(CiWait::Killed, 1), CiNext::Killed);
    }

    #[test]
    fn the_implement_prompt_names_the_skill_and_the_base() {
        let implement_prompt = |number, branch, base: Option<&Base>| {
            implement_prompt(crate::config::DEFAULT_IMPLEMENT, number, branch, base)
        };
        assert_eq!(
            implement_prompt(5, "feat/x", Some(&Base::Main)),
            "/afterhours:implement 5 auto\n\n\
             The afterhours driver created this worktree on branch `feat/x` from `origin/main`. \
             Open the PR against `main`."
        );
        let stacked = implement_prompt(
            6,
            "feat/y",
            Some(&Base::Stacked {
                branch: "feat/x".to_owned(),
            }),
        );
        assert!(stacked.contains("from `origin/feat/x`. Open the PR against `feat/x`."));
        assert!(!implement_prompt(6, "feat/y", None).contains("origin/"));
    }

    #[test]
    fn a_projects_own_implement_command_gets_the_number_and_the_base() {
        let prompt = implement_prompt(
            "/work-issue {issue} --unattended",
            12,
            "feat/x",
            Some(&Base::Main),
        );
        assert!(
            prompt.starts_with("/work-issue 12 --unattended\n"),
            "{prompt}"
        );
        assert!(prompt.contains("branch `feat/x` from `origin/main`. Open the PR against `main`."));
    }

    // The worker: whole issues with the fake GitHub, runner and workspace.

    fn completed(session: &str) -> runner::Outcome {
        runner::Outcome {
            session_id: Some(session.to_owned()),
            end: End::Completed {
                result: "ok".to_owned(),
            },
        }
    }

    fn effect(
        github: &Arc<FakeGithub>,
        number: u64,
        change: impl FnOnce(&mut Issue) + Send + 'static,
    ) -> Box<dyn FnOnce() + Send> {
        let github = Arc::clone(github);
        Box::new(move || github.edit(number, change))
    }

    /// The implement session claims the issue and opens a PR whose CI is `ci`.
    fn opens_pr(github: &Arc<FakeGithub>, number: u64, ci: CiStatus) -> Script {
        Script::Then(
            completed("implement"),
            effect(github, number, move |issue| {
                issue.assignees = vec!["owner".to_owned()];
                let mut pr = green_pr(number + 100);
                pr.ci = ci;
                pr.head_commit = "h1".to_owned();
                pr.merge_state = MergeState::Clean;
                issue.pull_requests = vec![pr];
            }),
        )
    }

    /// The implement session stops: unassigns, comments and maybe labels.
    fn asks(github: &Arc<FakeGithub>, number: u64, labels_itself: bool) -> Script {
        Script::Then(
            completed("implement"),
            effect(github, number, move |issue| {
                issue.assignees.clear();
                issue.comment_count += 1;
                if labels_itself {
                    issue.labels.push(picker::NEEDS_DESIGN.to_owned());
                }
            }),
        )
    }

    /// The implement session claims the issue and ends without PR or question.
    fn gives_up(github: &Arc<FakeGithub>, number: u64) -> Script {
        Script::Then(
            completed("implement"),
            effect(github, number, |issue| {
                issue.assignees = vec!["owner".to_owned()];
            }),
        )
    }

    fn review_ok() -> Script {
        Script::Outcome(completed("review"))
    }

    /// A fix-ci session that pushes `head` with CI `ci`.
    fn pushes_fix(github: &Arc<FakeGithub>, number: u64, head: &str, ci: CiStatus) -> Script {
        let head = head.to_owned();
        Script::Then(
            completed("fix"),
            effect(github, number, move |issue| {
                let pr = &mut issue.pull_requests[0];
                pr.head_commit = head;
                pr.ci = ci;
            }),
        )
    }

    struct World {
        driver: Handle,
        github: Arc<FakeGithub>,
        runner: Arc<FakeRunner>,
        workspace: Arc<FakeWorkspace>,
        log: String,
    }

    impl World {
        /// The driver on the run log `log` with these issues in M1 and the runner's script,
        /// launched on M1.
        async fn launched(
            log: &str,
            issues: Vec<Issue>,
            script: impl FnOnce(&Arc<FakeGithub>) -> Vec<Script>,
        ) -> Self {
            let world = Self::new(log, issues, script, FakeWorkspace::new("C:/w")).await;
            world.driver.send(start("M1")).await.unwrap();
            world
        }

        async fn new(
            log: &str,
            issues: Vec<Issue>,
            script: impl FnOnce(&Arc<FakeGithub>) -> Vec<Script>,
            workspace: FakeWorkspace,
        ) -> Self {
            Self::with_config(log, issues, script, workspace, test_config()).await
        }

        async fn with_config(
            log: &str,
            issues: Vec<Issue>,
            script: impl FnOnce(&Arc<FakeGithub>) -> Vec<Script>,
            workspace: FakeWorkspace,
            config: DriverConfig,
        ) -> Self {
            let github = Arc::new(FakeGithub::with("M1", issues));
            let runner = Arc::new(FakeRunner::scripted(script(&github)));
            let workspace = Arc::new(workspace);
            let driver = super::start(
                Store::open_shared_memory(log).unwrap(),
                Arc::clone(&github),
                Arc::clone(&runner),
                Arc::clone(&workspace),
                config,
            )
            .await
            .unwrap();
            Self {
                driver,
                github,
                runner,
                workspace,
                log: log.to_owned(),
            }
        }

        fn steps(&self, issue: u64) -> Vec<(Step, u32, Option<StepOutcome>)> {
            Store::open_shared_memory(&self.log)
                .unwrap()
                .steps_for_issue(issue)
                .unwrap()
                .into_iter()
                .map(|step| (step.step, step.attempt, step.outcome))
                .collect()
        }

        fn failures(&self) -> u32 {
            Store::open_shared_memory(&self.log)
                .unwrap()
                .load_run()
                .unwrap()
                .consecutive_failures
        }

        fn prompts(&self) -> Vec<String> {
            self.runner
                .calls()
                .into_iter()
                .map(|call| call.prompt)
                .collect()
        }

        fn reasons(&self) -> Vec<String> {
            self.driver
                .state()
                .needs_you
                .into_iter()
                .map(|item| item.reason)
                .collect()
        }

        /// Waits until the last step of `issue` has ended with `outcome`.
        async fn until_last_step(&self, issue: u64, outcome: StepOutcome) {
            eventually(&format!("#{issue}'s last step to end {outcome:?}"), || {
                self.steps(issue)
                    .last()
                    .is_some_and(|step| step.2 == Some(outcome))
            })
            .await;
            // The event that follows the row reaches the state shortly after.
            wait_until(&self.driver, |state| state.running.is_empty()).await;
        }
    }

    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn an_issue_goes_through_implement_review_and_green_ci() {
        let world = World::launched("worker-done", vec![issue(1, "owner")], |github| {
            vec![opens_pr(github, 1, CiStatus::Success), review_ok()]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;

        assert_eq!(
            world.steps(1),
            [
                (Step::Implement, 1, Some(StepOutcome::Done)),
                (Step::Review, 1, Some(StepOutcome::Done)),
                (Step::Ci, 1, Some(StepOutcome::Done)),
            ]
        );
        assert_eq!(
            world.workspace.calls(),
            [(1, "issue/1-issue-1".to_owned(), "origin/main".to_owned())]
        );
        let calls = world.runner.calls();
        assert!(
            calls[0]
                .prompt
                .starts_with("/afterhours:implement 1 auto\n")
        );
        assert_eq!(calls[1].prompt, "/afterhours:review 101");
        assert_eq!(calls[0].cwd, Path::new("C:/w/issue-1-issue-1"));
        assert_eq!(
            calls[0].transcript,
            Path::new("data/transcripts/1/implement-1.jsonl")
        );
        let state = world.driver.state();
        assert!(state.needs_you.is_empty());
        assert_eq!(state.run_state, RunState::Running);
        assert_eq!(world.failures(), 0);
    }

    #[tokio::test]
    async fn running_now_shows_the_step_and_its_transcript() {
        let world = World::launched("worker-running", vec![issue(1, "owner")], |github| {
            vec![opens_pr(github, 1, CiStatus::Pending), review_ok()]
        })
        .await;
        wait_until(&world.driver, |state| {
            state.running.first().is_some_and(|r| r.step == Step::Ci)
        })
        .await;
        let running = world.driver.state().running.remove(0);
        assert_eq!(running.issue.number, 1);
        assert!(running.step_started_at > 0);
        assert_eq!(running.transcript, None, "no session runs while CI does");

        world
            .github
            .edit(1, |issue| issue.pull_requests[0].ci = CiStatus::Success);
        world.until_last_step(1, StepOutcome::Done).await;
    }

    #[tokio::test]
    async fn a_question_stops_the_issue_and_the_driver_adds_needs_design() {
        let world = World::launched("worker-question", vec![issue(1, "owner")], |github| {
            vec![asks(github, 1, false)]
        })
        .await;
        world.until_last_step(1, StepOutcome::Stopped).await;
        assert_eq!(
            world.github.labels_added(),
            [(1, "needs-design".to_owned())]
        );
        assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
        assert_eq!(world.prompts().len(), 1, "no review after a stop");
        assert_eq!(world.failures(), 0, "a question is no failure");
    }

    #[tokio::test]
    async fn a_stop_that_added_needs_design_gets_no_second_label() {
        let world = World::launched("worker-labelled", vec![issue(1, "owner")], |github| {
            vec![asks(github, 1, true)]
        })
        .await;
        world.until_last_step(1, StepOutcome::Stopped).await;
        assert!(world.github.labels_added().is_empty());
    }

    #[tokio::test]
    async fn an_implement_session_without_pr_or_question_fails() {
        let world = World::launched("worker-no-pr", vec![issue(1, "owner")], |github| {
            vec![gives_up(github, 1)]
        })
        .await;
        world.until_last_step(1, StepOutcome::Failed).await;
        assert_eq!(
            world.reasons(),
            ["the implement session ended without a PR or a question"]
        );
        assert_eq!(world.failures(), 1);
        assert_eq!(world.driver.state().run_state, RunState::Running);
    }

    #[tokio::test]
    async fn a_timed_out_session_fails_even_with_a_pr() {
        let world = World::launched("worker-timeout", vec![issue(1, "owner")], |github| {
            vec![Script::Then(
                runner::Outcome {
                    session_id: Some("s".to_owned()),
                    end: End::TimedOut,
                },
                effect(github, 1, |issue| issue.pull_requests = vec![green_pr(101)]),
            )]
        })
        .await;
        world.until_last_step(1, StepOutcome::Failed).await;
        assert_eq!(
            world.reasons(),
            ["the implement session ran past the step timeout"]
        );
    }

    #[tokio::test]
    async fn a_worktree_that_cannot_be_made_fails_the_issue() {
        let world = World::new(
            "worker-worktree",
            vec![issue(1, "owner")],
            |_| Vec::new(),
            FakeWorkspace::failing("disk full"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        wait_until(&world.driver, |state| !state.needs_you.is_empty()).await;
        assert_eq!(world.reasons()[0], "cannot create the worktree: disk full");
        assert!(world.runner.calls().is_empty());
    }

    #[tokio::test]
    async fn two_failures_in_a_row_pause_the_pipeline() {
        let issues = vec![issue(1, "owner"), issue(2, "owner"), issue(3, "owner")];
        let world = World::launched("worker-two-failures", issues, |github| {
            vec![gives_up(github, 1), gives_up(github, 2)]
        })
        .await;
        wait_until(&world.driver, |state| state.run_state == RunState::Paused).await;
        let reasons = world.reasons();
        assert_eq!(reasons.len(), 3);
        assert_eq!(reasons[2], PAUSED_AFTER_FAILURES);
        assert_eq!(
            world.failures(),
            0,
            "the count starts again after the pause"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(world.prompts().len(), 2, "#3 waits for the owner");
    }

    #[tokio::test]
    async fn a_question_between_two_failures_is_not_counted() {
        let issues = vec![issue(1, "owner"), issue(2, "owner")];
        let world = World::launched("worker-fail-ask", issues, |github| {
            vec![gives_up(github, 1), asks(github, 2, true)]
        })
        .await;
        world.until_last_step(2, StepOutcome::Stopped).await;
        assert_eq!(world.driver.state().run_state, RunState::Running);
        assert_eq!(world.failures(), 1);
    }

    #[tokio::test]
    async fn stop_kills_the_session_and_keeps_the_assignee() {
        let world = World::launched("worker-stop", vec![issue(1, "owner")], |_| {
            vec![Script::UntilKilled {
                session_id: "s1".to_owned(),
            }]
        })
        .await;
        world
            .github
            .edit(1, |issue| issue.assignees = vec!["owner".to_owned()]);
        wait_until(&world.driver, |state| {
            state
                .running
                .first()
                .and_then(|r| r.transcript.as_deref())
                .is_some_and(|t| t.ends_with("implement-1.jsonl"))
        })
        .await;
        world
            .driver
            .send(Command::Stop { issue: None })
            .await
            .unwrap();
        world.until_last_step(1, StepOutcome::Killed).await;

        let state = world.driver.state();
        assert_eq!(state.run_state, RunState::Stopped);
        assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
        assert!(world.github.labels_added().is_empty());
        let issues = world.github.milestone_issues("M1").await.unwrap();
        assert_eq!(issues[0].assignees, ["owner"], "the assignee stays");
        assert_eq!(world.failures(), 0, "a stop is no failure");
    }

    #[tokio::test]
    async fn pause_lets_the_current_issue_finish_then_waits() {
        let issues = vec![issue(1, "owner"), issue(2, "owner")];
        let world = World::launched("worker-pause", issues, |github| {
            vec![opens_pr(github, 1, CiStatus::Pending), review_ok()]
        })
        .await;
        wait_until(&world.driver, |state| {
            state.running.first().is_some_and(|r| r.step == Step::Ci)
        })
        .await;
        world.driver.send(Command::Pause).await.unwrap();
        assert_eq!(world.driver.state().run_state, RunState::Pausing);

        world
            .github
            .edit(1, |issue| issue.pull_requests[0].ci = CiStatus::Success);
        wait_until(&world.driver, |state| state.run_state == RunState::Paused).await;
        assert_eq!(world.steps(1).last().unwrap().2, Some(StepOutcome::Done));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(world.prompts().len(), 2, "#2 is not picked while paused");
    }

    #[tokio::test]
    async fn the_idle_driver_wakes_when_github_changes() {
        let mut waiting = issue(1, "owner");
        waiting.labels = vec![picker::NEEDS_DESIGN.to_owned()];
        let world = World::launched("worker-idle", vec![waiting], |github| {
            vec![opens_pr(github, 1, CiStatus::Success), review_ok()]
        })
        .await;
        wait_until(&world.driver, |state| {
            state.milestones[0].synced_at.is_some()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(world.runner.calls().is_empty(), "nothing is ready");

        // The owner answers and removes the label.
        world.github.edit(1, |issue| issue.labels.clear());
        world.until_last_step(1, StepOutcome::Done).await;
        assert_eq!(world.prompts().len(), 2);
    }

    #[tokio::test]
    async fn a_stacked_issue_branches_from_the_waiting_pr() {
        let mut waiting = issue(1, "owner");
        waiting.assignees = vec!["owner".to_owned()];
        let mut pr = green_pr(101);
        pr.head_branch = "feat/one".to_owned();
        waiting.pull_requests = vec![pr];
        let mut blocked = issue(2, "owner");
        blocked.blocked_by = vec![Relation {
            number: 1,
            open: true,
        }];
        blocked.body = "Branch `feat/two` · size S".to_owned();
        let world = World::launched("worker-stack", vec![waiting, blocked], |github| {
            vec![opens_pr(github, 2, CiStatus::Success), review_ok()]
        })
        .await;
        world.until_last_step(2, StepOutcome::Done).await;
        assert_eq!(
            world.workspace.calls(),
            [(2, "feat/two".to_owned(), "origin/feat/one".to_owned())]
        );
        assert!(world.prompts()[0].contains("Open the PR against `feat/one`."));
    }

    #[tokio::test]
    async fn a_usage_limit_waits_for_the_reset_and_resumes_the_session() {
        let world = World::launched("worker-limit", vec![issue(1, "owner")], |github| {
            vec![
                Script::Outcome(runner::Outcome {
                    session_id: Some("s1".to_owned()),
                    end: End::UsageLimit {
                        resets_at: Some(now_unix() + 2),
                    },
                }),
                opens_pr(github, 1, CiStatus::Success),
                review_ok(),
            ]
        })
        .await;
        wait_until(&world.driver, |state| {
            state
                .running
                .first()
                .is_some_and(|r| r.waiting_for_limit_until.is_some())
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;

        let calls = world.runner.calls();
        assert_eq!(calls[1].resume.as_deref(), Some("s1"));
        assert_eq!(calls[1].prompt, LIMIT_RESET_PROMPT);
        assert_eq!(
            calls[1].transcript, calls[0].transcript,
            "the same step goes on"
        );
        assert!(world.reasons().is_empty());
        assert_eq!(world.failures(), 0, "a usage limit is no failure");
        assert_eq!(world.steps(1)[0].0, Step::Implement);
        assert_eq!(world.steps(1).len(), 3);
    }

    #[tokio::test]
    async fn a_restart_resumes_the_interrupted_step() {
        let log = "worker-restart";
        {
            let mut store = Store::open_shared_memory(log).unwrap();
            store.save_state(&running_on("M1")).unwrap();
            store.set_running(1, "M1").unwrap();
            store
                .start_step(&NewStep {
                    issue: 1,
                    step: Step::Implement,
                    attempt: 1,
                    session_id: Some("s-old".to_owned()),
                    worktree: Some(PathBuf::from("C:/w/issue-1-x")),
                    branch: Some("issue/1-x".to_owned()),
                    started_at: 1,
                })
                .unwrap();
            // Keep the database alive while the driver opens it.
            let mut claimed = issue(1, "owner");
            claimed.assignees = vec!["owner".to_owned()];
            let world = World::new(
                log,
                vec![claimed],
                |github| vec![opens_pr(github, 1, CiStatus::Success), review_ok()],
                FakeWorkspace::new("C:/w"),
            )
            .await;
            world.until_last_step(1, StepOutcome::Done).await;

            let calls = world.runner.calls();
            assert_eq!(calls[0].resume.as_deref(), Some("s-old"));
            assert_eq!(calls[0].prompt, INTERRUPTED_PROMPT);
            assert_eq!(calls[0].cwd, Path::new("C:/w/issue-1-x"));
            assert_eq!(
                world.workspace.calls(),
                [(1, "issue/1-x".to_owned(), "origin/main".to_owned())],
                "the recorded branch, not one from the title"
            );
            let steps: Vec<StepRecord> = Store::open_shared_memory(log)
                .unwrap()
                .steps_for_issue(1)
                .unwrap();
            assert_eq!(
                steps[0].outcome,
                Some(StepOutcome::Done),
                "the same row ends"
            );
            assert_eq!(steps.len(), 3);
            drop(store);
        }
    }

    #[tokio::test]
    async fn a_restart_resumes_an_interrupted_fix_ci_session_from_its_transcript() {
        let log = "worker-restart-ci";
        let data = tempfile::tempdir().unwrap();
        let transcript = runner::transcript_path(data.path(), 1, "ci", 2);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-fix\"}
",
        )
        .unwrap();
        let mut store = Store::open_shared_memory(log).unwrap();
        store.save_state(&running_on("M1")).unwrap();
        store.set_running(1, "M1").unwrap();
        store
            .start_step(&NewStep {
                issue: 1,
                step: Step::Ci,
                attempt: 2,
                session_id: None,
                worktree: Some(PathBuf::from("C:/w/x")),
                branch: Some("issue/1-x".to_owned()),
                started_at: 1,
            })
            .unwrap();
        let mut claimed = issue(1, "owner");
        claimed.assignees = vec!["owner".to_owned()];
        let mut pr = green_pr(101);
        pr.ci = CiStatus::Failure;
        claimed.pull_requests = vec![pr];
        let github = Arc::new(FakeGithub::with("M1", vec![claimed]));
        let runner = Arc::new(FakeRunner::scripted([pushes_fix(
            &github,
            1,
            "h2",
            CiStatus::Success,
        )]));
        let config = DriverConfig {
            data_dir: data.path().to_owned(),
            ..test_config()
        };
        let driver = super::start(
            Store::open_shared_memory(log).unwrap(),
            github,
            Arc::clone(&runner),
            Arc::new(FakeWorkspace::new("C:/w")),
            config,
        )
        .await
        .unwrap();
        eventually("the CI steps to end", || {
            let steps = store.steps_for_issue(1).unwrap();
            steps.len() == 2
                && steps
                    .iter()
                    .all(|step| step.outcome == Some(StepOutcome::Done))
        })
        .await;
        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].resume.as_deref(), Some("s-fix"));
        assert_eq!(calls[0].prompt, INTERRUPTED_PROMPT);
        assert!(driver.state().needs_you.is_empty());
    }

    #[tokio::test]
    async fn a_restart_during_the_last_ci_wait_gives_no_new_fix_ci_sessions() {
        let log = "worker-restart-ci-budget";
        let mut store = Store::open_shared_memory(log).unwrap();
        store.save_state(&running_on("M1")).unwrap();
        store.set_running(1, "M1").unwrap();
        // Three fix-ci sessions ran; the driver died waiting for CI after the third.
        for attempt in 1..=MAX_FIX_CI {
            let row = store
                .start_step(&NewStep {
                    issue: 1,
                    step: Step::Ci,
                    attempt,
                    session_id: Some(format!("fix-{attempt}")),
                    worktree: Some(PathBuf::from("C:/w/x")),
                    branch: Some("issue/1-x".to_owned()),
                    started_at: 1,
                })
                .unwrap();
            store.end_step(row, 2, StepOutcome::Done).unwrap();
        }
        store
            .start_step(&NewStep {
                issue: 1,
                step: Step::Ci,
                attempt: MAX_FIX_CI + 1,
                session_id: None,
                worktree: Some(PathBuf::from("C:/w/x")),
                branch: Some("issue/1-x".to_owned()),
                started_at: 1,
            })
            .unwrap();
        let mut claimed = issue(1, "owner");
        claimed.assignees = vec!["owner".to_owned()];
        let mut pr = green_pr(101);
        pr.ci = CiStatus::Failure;
        claimed.pull_requests = vec![pr];
        let github = Arc::new(FakeGithub::with("M1", vec![claimed]));
        let runner = Arc::new(FakeRunner::default());
        let driver = super::start(
            Store::open_shared_memory(log).unwrap(),
            github,
            Arc::clone(&runner),
            Arc::new(FakeWorkspace::new("C:/w")),
            test_config(),
        )
        .await
        .unwrap();
        eventually("the CI step to fail", || {
            store
                .steps_for_issue(1)
                .unwrap()
                .last()
                .is_some_and(|step| step.outcome == Some(StepOutcome::Failed))
        })
        .await;
        wait_until(&driver, |state| !state.needs_you.is_empty()).await;
        assert!(runner.calls().is_empty(), "no fourth fix-ci session");
        assert_eq!(
            driver.state().needs_you[0].reason,
            "CI is still red after 3 fix-ci attempts"
        );
    }

    #[tokio::test]
    async fn no_resume_after_a_stop() {
        let log = "worker-restart-stopped";
        let mut store = Store::open_shared_memory(log).unwrap();
        let mut stopped = running_on("M1");
        apply(&mut stopped, Command::Stop { issue: None }).unwrap();
        store.save_state(&stopped).unwrap();
        store.set_running(1, "M1").unwrap();
        store
            .start_step(&NewStep {
                issue: 1,
                step: Step::Review,
                attempt: 1,
                session_id: Some("s".to_owned()),
                worktree: Some(PathBuf::from("C:/w/x")),
                branch: None,
                started_at: 1,
            })
            .unwrap();
        let world = World::new(
            log,
            vec![issue(1, "owner")],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w"),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(world.runner.calls().is_empty());
    }

    #[tokio::test]
    async fn red_ci_starts_fix_ci_until_green() {
        let world = World::launched("worker-fix-ci", vec![issue(1, "owner")], |github| {
            vec![
                opens_pr(github, 1, CiStatus::Failure),
                review_ok(),
                pushes_fix(github, 1, "h2", CiStatus::Success),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        assert_eq!(world.prompts()[2], "/afterhours:fix-ci 101");
        assert_eq!(
            world.runner.calls()[2].transcript,
            Path::new("data/transcripts/1/ci-1.jsonl")
        );
        let ci: Vec<_> = world
            .steps(1)
            .into_iter()
            .filter(|s| s.0 == Step::Ci)
            .collect();
        assert_eq!(
            ci,
            [
                (Step::Ci, 1, Some(StepOutcome::Done)),
                (Step::Ci, 2, Some(StepOutcome::Done)),
            ]
        );
        assert!(world.reasons().is_empty());
    }

    #[tokio::test]
    async fn ci_still_red_after_three_fix_attempts_needs_you() {
        let world = World::launched("worker-ci-red", vec![issue(1, "owner")], |github| {
            vec![
                opens_pr(github, 1, CiStatus::Failure),
                review_ok(),
                pushes_fix(github, 1, "h2", CiStatus::Failure),
                pushes_fix(github, 1, "h3", CiStatus::Failure),
                pushes_fix(github, 1, "h4", CiStatus::Failure),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Failed).await;
        assert_eq!(world.prompts().len(), 5, "three fix-ci sessions");
        assert_eq!(world.reasons(), ["CI is still red after 3 fix-ci attempts"]);
        assert_eq!(world.failures(), 1);
    }

    #[tokio::test]
    async fn a_fix_ci_session_that_pushes_nothing_ends_the_issue() {
        let world = World::launched("worker-no-fix", vec![issue(1, "owner")], |github| {
            vec![
                opens_pr(github, 1, CiStatus::Failure),
                review_ok(),
                Script::Outcome(completed("fix")),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Failed).await;
        assert!(world.reasons()[0].contains("pushed no fix"));
    }

    #[tokio::test]
    async fn a_pr_without_checks_is_done_after_the_grace() {
        let world = World::launched("worker-no-checks", vec![issue(1, "owner")], |github| {
            vec![opens_pr(github, 1, CiStatus::None), review_ok()]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        assert!(world.reasons().is_empty());
    }

    // Merging and handing over.

    /// The implement session opens PR 101 from the issue's own branch, with `auto-merge` on
    /// the issue, CI `ci` and merge state `merge_state`.
    fn opens_approved_pr(
        github: &Arc<FakeGithub>,
        number: u64,
        ci: CiStatus,
        merge_state: MergeState,
    ) -> Script {
        Script::Then(
            completed("implement"),
            effect(github, number, move |issue| {
                issue.assignees = vec!["owner".to_owned()];
                issue.labels.push(picker::AUTO_MERGE.to_owned());
                let mut pr = green_pr(number + 100);
                pr.ci = ci;
                pr.head_commit = "h1".to_owned();
                pr.head_branch = worktree::branch_name(issue);
                pr.merge_state = merge_state;
                issue.pull_requests = vec![pr];
            }),
        )
    }

    fn merge_write(pr: u64, head: &str) -> Write {
        Write::Merge {
            pr,
            head: head.to_owned(),
            method: MergeMethod::Squash,
        }
    }

    #[tokio::test]
    async fn an_approved_green_pr_is_merged_and_its_worktree_removed() {
        let world = World::launched("merge-approved", vec![issue(1, "owner")], |github| {
            vec![
                opens_approved_pr(github, 1, CiStatus::Success, MergeState::Clean),
                review_ok(),
            ]
        })
        .await;
        eventually("the worktree's removal", || {
            !world.workspace.removed().is_empty()
        })
        .await;
        assert_eq!(world.github.writes(), [merge_write(101, "h1")]);
        assert_eq!(
            world.workspace.removed(),
            [("issue/1-issue-1".to_owned(), "h1".to_owned())]
        );
        assert!(world.reasons().is_empty());
        assert_eq!(world.failures(), 0);
        wait_until(&world.driver, |state| state.milestones[0].done.len() == 1).await;
        assert!(
            world.driver.state().milestones[0]
                .waiting_for_merge
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_pr_behind_main_is_updated_and_merged_after_ci_passes_again() {
        let world = World::launched("merge-behind", vec![issue(1, "owner")], |github| {
            vec![
                opens_approved_pr(github, 1, CiStatus::Success, MergeState::Behind),
                review_ok(),
            ]
        })
        .await;
        eventually("the update-branch", || !world.github.writes().is_empty()).await;
        assert_eq!(
            world.github.writes(),
            [Write::UpdateBranch {
                pr: 101,
                head: "h1".to_owned()
            }]
        );
        // CI runs again on the updated head: no merge until it is green.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(world.github.writes().len(), 1, "no merge while CI runs");

        world
            .github
            .edit(1, |issue| issue.pull_requests[0].ci = CiStatus::Success);
        eventually("the merge", || world.github.writes().len() == 2).await;
        assert_eq!(world.github.writes()[1], merge_write(101, "h1+main"));
        let ci: Vec<_> = world
            .steps(1)
            .into_iter()
            .filter(|s| s.0 == Step::Ci)
            .collect();
        assert_eq!(
            ci,
            [
                (Step::Ci, 1, Some(StepOutcome::Done)),
                (Step::Ci, 2, Some(StepOutcome::Done)),
            ]
        );
    }

    #[tokio::test]
    async fn red_ci_after_an_update_gets_fix_ci_before_the_merge() {
        let world = World::launched("merge-behind-red", vec![issue(1, "owner")], |github| {
            vec![
                opens_approved_pr(github, 1, CiStatus::Success, MergeState::Behind),
                review_ok(),
                pushes_fix(github, 1, "h2", CiStatus::Success),
            ]
        })
        .await;
        eventually("the update-branch", || !world.github.writes().is_empty()).await;
        world
            .github
            .edit(1, |issue| issue.pull_requests[0].ci = CiStatus::Failure);
        eventually("the merge", || world.github.writes().len() == 2).await;
        assert_eq!(world.prompts()[2], "/afterhours:fix-ci 101");
        assert_eq!(world.github.writes()[1], merge_write(101, "h2"));
    }

    #[tokio::test]
    async fn a_green_pr_without_auto_merge_waits_for_the_owner() {
        let world = World::launched("merge-hand-over", vec![issue(1, "owner")], |github| {
            vec![opens_pr(github, 1, CiStatus::Success), review_ok()]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        wait_until(&world.driver, |state| {
            state.milestones[0].waiting_for_merge.len() == 1
        })
        .await;
        let waiting = &world.driver.state().milestones[0].waiting_for_merge[0];
        assert_eq!((waiting.number, waiting.note.as_deref()), (1, None));
        assert!(world.github.writes().is_empty());
        assert!(world.reasons().is_empty());
        assert_eq!(world.failures(), 0);
    }

    #[tokio::test]
    async fn an_approved_pr_the_gate_holds_waits_with_the_reason() {
        let mut gpu = issue(1, "owner");
        gpu.labels = vec!["needs-gpu".to_owned()];
        let world = World::launched("merge-gpu", vec![gpu], |github| {
            vec![
                opens_approved_pr(github, 1, CiStatus::Success, MergeState::Clean),
                review_ok(),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        wait_until(&world.driver, |state| {
            state.milestones[0].waiting_for_merge.len() == 1
        })
        .await;
        assert_eq!(
            world.driver.state().milestones[0].waiting_for_merge[0]
                .note
                .as_deref(),
            Some("labelled needs-gpu, which never auto-merges")
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(world.github.writes().is_empty(), "never merged");
    }

    #[tokio::test]
    async fn a_refused_merge_goes_to_needs_you() {
        let world = World::launched("merge-refused", vec![issue(1, "owner")], |github| {
            github.fail_merges("405 Pull Request is not mergeable");
            vec![
                opens_approved_pr(github, 1, CiStatus::Success, MergeState::Clean),
                review_ok(),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        eventually("the failure", || !world.reasons().is_empty()).await;
        assert!(world.reasons()[0].starts_with("cannot merge PR #101"));
        assert_eq!(world.failures(), 1);
    }

    #[tokio::test]
    async fn an_approved_pr_left_green_is_merged_between_issues() {
        // A restart between CI and the merge, or auto-merge added after the hand-over.
        let mut left = issue(1, "owner");
        left.labels = vec![picker::AUTO_MERGE.to_owned()];
        left.assignees = vec!["owner".to_owned()];
        left.pull_requests = vec![green_pr(101)];
        let world = World::launched("merge-between", vec![left], |_| Vec::new()).await;
        eventually("the merge", || !world.github.writes().is_empty()).await;
        assert_eq!(world.github.writes(), [merge_write(101, "abc123")]);
        assert!(world.runner.calls().is_empty());
    }

    #[tokio::test]
    async fn a_merge_github_refused_between_issues_is_not_tried_again() {
        let mut left = issue(1, "owner");
        left.labels = vec![picker::AUTO_MERGE.to_owned()];
        left.assignees = vec!["owner".to_owned()];
        left.pull_requests = vec![green_pr(101)];
        let world = World::launched("merge-between-refused", vec![left], |github| {
            github.fail_merges("405 Base branch was modified");
            Vec::new()
        })
        .await;
        eventually("the report", || !world.reasons().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(world.github.writes().len(), 1, "once per head");
        assert_eq!(world.reasons().len(), 1);
        assert!(world.reasons()[0].starts_with("cannot merge PR #101"));
        assert_eq!(world.failures(), 0);
    }

    /// Issue 1, closed by the owner's merge of PR 101 from `feat/one` at `h9`.
    fn merged_by_owner() -> Issue {
        let mut merged = issue(1, "owner");
        merged.open = false;
        let mut pr = green_pr(101);
        pr.state = PrState::Merged;
        pr.head_branch = "feat/one".to_owned();
        pr.head_commit = "h9".to_owned();
        merged.pull_requests = vec![pr];
        merged
    }

    #[tokio::test]
    async fn the_worktree_goes_after_the_owner_merges() {
        let world = World::new(
            "merge-by-owner",
            vec![merged_by_owner()],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w").with_worktree("feat/one"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        eventually("the removal", || !world.workspace.has_worktree("feat/one")).await;
        assert_eq!(
            world.workspace.removed(),
            [("feat/one".to_owned(), "h9".to_owned())]
        );
        assert!(world.github.writes().is_empty());
    }

    #[tokio::test]
    async fn a_dirty_worktree_is_kept_and_reported_once() {
        let world = World::new(
            "merge-dirty",
            vec![merged_by_owner()],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w")
                .with_worktree("feat/one")
                .dirty("feat/one"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        eventually("the report", || !world.reasons().is_empty()).await;
        // Several more reads (one every 20 ms): still one item.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            world.reasons(),
            [format!(
                "worktree kept after the merge: the worktree has uncommitted changes ({})",
                world.workspace.path("feat/one").display()
            )]
        );
        assert!(world.workspace.has_worktree("feat/one"));
        assert!(world.workspace.removed().is_empty());
        assert_eq!(world.failures(), 0);
    }
    // Handing back, the review limit and restarts between steps.

    impl World {
        async fn stop_at(&self, step: Step) {
            wait_until(&self.driver, |state| {
                state
                    .running
                    .first()
                    .is_some_and(|r| r.step == step && r.transcript.is_some())
            })
            .await;
            eventually("the session", || !self.runner.calls().is_empty()).await;
            self.driver
                .send(Command::Stop { issue: None })
                .await
                .unwrap();
            eventually("the kill", || {
                self.steps(1)
                    .last()
                    .is_some_and(|step| step.2 == Some(StepOutcome::Killed))
            })
            .await;
            // The worker keeps the issue claimed before it takes the next.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn assignees(&self, number: u64) -> Vec<String> {
            let issues = self.github.milestone_issues("M1").await.unwrap();
            let issue = issues.into_iter().find(|issue| issue.number == number);
            issue.unwrap().assignees
        }
    }

    fn until_killed(session: &str) -> Script {
        Script::UntilKilled {
            session_id: session.to_owned(),
        }
    }

    #[tokio::test]
    async fn a_stop_during_review_and_an_unassign_resume_the_review_on_the_same_pr() {
        let mut approved = issue(1, "owner");
        approved.labels = vec![picker::AUTO_MERGE.to_owned()];
        let world = World::launched("back-review", vec![approved], |github| {
            vec![
                opens_pr(github, 1, CiStatus::Success),
                until_killed("s-review"),
                review_ok(),
            ]
        })
        .await;
        eventually("the review", || world.runner.calls().len() == 2).await;
        world.stop_at(Step::Review).await;
        assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);

        // Start alone leaves the stopped issue alone, and does not merge its unreviewed PR.
        world.driver.send(start("M1")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(world.prompts().len(), 2);
        assert!(world.github.writes().is_empty(), "never merged unreviewed");
        assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);

        // The owner unassigns it on GitHub.
        world.github.edit(1, |issue| issue.assignees.clear());
        eventually("the merge", || !world.github.writes().is_empty()).await;
        let calls = world.runner.calls();
        assert_eq!(calls.len(), 3, "no second implement session");
        assert_eq!(calls[2].resume.as_deref(), Some("s-review"));
        assert_eq!(calls[2].prompt, STOPPED_PROMPT);
        assert_eq!(
            world.steps(1)[1..3],
            [
                (Step::Review, 1, Some(StepOutcome::Killed)),
                (Step::Review, 2, Some(StepOutcome::Done)),
            ]
        );
        assert_eq!(
            calls[2].transcript,
            Path::new("data/transcripts/1/review-2.jsonl"),
            "a new file for the new step"
        );
        assert_eq!(world.github.assigned(), [1], "the driver claims it again");
        assert_eq!(world.github.writes(), [merge_write(101, "h1")]);
        assert!(world.reasons().is_empty());
    }

    #[tokio::test]
    async fn a_stopped_implement_session_goes_on_after_the_hand_back() {
        let world = World::launched("back-implement", vec![issue(1, "owner")], |github| {
            vec![
                until_killed("s1"),
                opens_pr(github, 1, CiStatus::Success),
                review_ok(),
            ]
        })
        .await;
        world.stop_at(Step::Implement).await;
        assert_eq!(
            world.assignees(1).await,
            ["owner"],
            "claimed, though its session had not claimed it yet"
        );
        world.driver.send(start("M1")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(world.prompts().len(), 1);

        world.driver.hand_back(1).await.unwrap();
        assert!(world.reasons().is_empty());
        world.until_last_step(1, StepOutcome::Done).await;
        let calls = world.runner.calls();
        assert_eq!(calls[1].resume.as_deref(), Some("s1"));
        assert_eq!(calls[1].prompt, STOPPED_PROMPT);
        assert_eq!(world.assignees(1).await, ["owner"]);
    }

    #[tokio::test]
    async fn an_answered_question_resumes_its_session() {
        let world = World::launched("back-question", vec![issue(1, "owner")], |github| {
            vec![
                asks(github, 1, true),
                opens_pr(github, 1, CiStatus::Success),
                review_ok(),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Stopped).await;
        world.driver.hand_back(1).await.unwrap();
        world.until_last_step(1, StepOutcome::Done).await;
        let calls = world.runner.calls();
        assert_eq!(calls[1].resume.as_deref(), Some("implement"));
        assert_eq!(calls[1].prompt, ANSWERED_PROMPT);
        assert!(world.reasons().is_empty());
    }

    #[tokio::test]
    async fn a_session_claude_no_longer_has_starts_afresh() {
        let world = World::launched("back-gone", vec![issue(1, "owner")], |github| {
            vec![
                asks(github, 1, true),
                Script::Outcome(runner::Outcome {
                    session_id: None,
                    end: End::Failed {
                        exit_code: Some(1),
                        error: "No conversation found with session ID: implement".to_owned(),
                    },
                }),
                opens_pr(github, 1, CiStatus::Success),
                review_ok(),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Stopped).await;
        world.driver.hand_back(1).await.unwrap();
        world.until_last_step(1, StepOutcome::Done).await;
        let calls = world.runner.calls();
        assert_eq!(calls[2].resume, None);
        assert!(
            calls[2]
                .prompt
                .starts_with("/afterhours:implement 1 auto\n")
        );
        assert_eq!(calls[2].transcript, calls[1].transcript);
    }

    #[tokio::test]
    async fn a_pr_handed_back_after_the_hand_over_is_reviewed_with_the_owners_comments() {
        let world = World::launched("back-handed-over", vec![issue(1, "owner")], |github| {
            vec![
                opens_pr(github, 1, CiStatus::Success),
                review_ok(),
                review_ok(),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        world.driver.hand_back(1).await.unwrap();
        eventually("the second review", || world.prompts().len() == 3).await;
        assert_eq!(
            world.prompts()[2],
            format!("/afterhours:review 101\n\n{HANDED_BACK_NOTE}")
        );
        wait_until(&world.driver, |state| {
            state.milestones[0].waiting_for_merge.len() == 1
        })
        .await;
        assert_eq!(world.steps(1).last().unwrap().1, 2, "CI is step 2 now");
    }

    #[tokio::test]
    async fn a_failed_issue_is_not_taken_again_until_it_is_handed_back() {
        let world = World::launched("back-failed", vec![issue(1, "owner")], |_| {
            // It ends before it claimed the issue.
            vec![Script::Outcome(completed("implement"))]
        })
        .await;
        world.until_last_step(1, StepOutcome::Failed).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(world.prompts().len(), 1);
        assert_eq!(world.assignees(1).await, ["owner"]);
        assert_eq!(world.driver.state().run_state, RunState::Running);
    }

    #[tokio::test]
    async fn the_running_issue_cannot_be_handed_back() {
        let world = World::launched("back-running", vec![issue(1, "owner")], |_| {
            vec![until_killed("s1")]
        })
        .await;
        wait_until(&world.driver, |state| state.running.len() == 1).await;
        assert!(matches!(
            world.driver.hand_back(1).await,
            Err(CommandError::Rejected(_))
        ));
    }

    #[tokio::test]
    async fn at_the_review_limit_the_driver_waits_and_says_so_until_a_pr_is_gone() {
        let config = DriverConfig {
            max_waiting_prs: 1,
            ..test_config()
        };
        let world = World::with_config(
            "limit",
            vec![issue(1, "owner"), issue(2, "owner")],
            |github| {
                vec![
                    opens_pr(github, 1, CiStatus::Success),
                    review_ok(),
                    opens_pr(github, 2, CiStatus::Success),
                    review_ok(),
                ]
            },
            FakeWorkspace::new("C:/w"),
            config,
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        wait_until(&world.driver, |state| state.milestones[0].hold.is_some()).await;
        let hold = world.driver.state().milestones[0].hold.unwrap();
        assert_eq!(hold.reason(), "1 PR waits for your review");
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(world.prompts().len(), 2, "#2 does not start");
        assert_eq!(world.driver.state().run_state, RunState::Running);

        world.github.edit(1, |issue| {
            issue.open = false;
            issue.pull_requests[0].state = PrState::Merged;
        });
        world.until_last_step(2, StepOutcome::Done).await;
        assert_eq!(world.prompts().len(), 4);
    }

    #[tokio::test]
    async fn a_restart_between_two_steps_goes_on_with_the_next() {
        let log = "restart-between";
        let mut store = Store::open_shared_memory(log).unwrap();
        store.save_state(&running_on("M1")).unwrap();
        store.set_running(1, "M1").unwrap();
        let row = store
            .start_step(&NewStep {
                issue: 1,
                step: Step::Implement,
                attempt: 1,
                session_id: Some("s".to_owned()),
                worktree: None,
                branch: Some("issue/1-x".to_owned()),
                started_at: 1,
            })
            .unwrap();
        store.end_step(row, 2, StepOutcome::Done).unwrap();
        let mut claimed = issue(1, "owner");
        claimed.assignees = vec!["owner".to_owned()];
        claimed.pull_requests = vec![green_pr(101)];
        let world = World::new(
            log,
            vec![claimed],
            |_| vec![review_ok()],
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        eventually("the CI step", || world.steps(1).len() == 3).await;
        assert_eq!(world.prompts(), ["/afterhours:review 101"]);
    }

    #[tokio::test]
    async fn a_restart_while_pausing_pauses_when_the_issue_had_ended() {
        let log = "restart-pausing";
        let mut store = Store::open_shared_memory(log).unwrap();
        let mut state = running_on("M1");
        state.run_state = RunState::Pausing;
        store.save_state(&state).unwrap();
        let driver = start_on(log, FakeGithub::with("M1", Vec::new())).await;
        assert_eq!(driver.state().run_state, RunState::Paused);

        // Interrupted, but the owner closed the issue meanwhile.
        store.set_running(1, "M1").unwrap();
        store
            .start_step(&NewStep {
                issue: 1,
                step: Step::Review,
                attempt: 1,
                session_id: None,
                worktree: None,
                branch: None,
                started_at: 1,
            })
            .unwrap();
        let driver = start_on(log, FakeGithub::with("M1", vec![merged_by_owner()])).await;
        wait_until(&driver, |state| state.run_state == RunState::Paused).await;
        assert!(driver.state().running.is_empty());
    }

    #[tokio::test]
    async fn an_approved_pr_behind_main_is_updated_between_issues() {
        let mut left = issue(1, "owner");
        left.labels = vec![picker::AUTO_MERGE.to_owned()];
        left.assignees = vec!["owner".to_owned()];
        let mut pr = green_pr(101);
        pr.behind = Some(2);
        left.pull_requests = vec![pr];
        let world = World::launched("behind-between", vec![left], |_| Vec::new()).await;
        eventually("the update", || !world.github.writes().is_empty()).await;
        assert!(matches!(
            world.github.writes()[0],
            Write::UpdateBranch { pr: 101, .. }
        ));
        wait_until(&world.driver, |state| state.running.len() == 1).await;
        let running = world.driver.state().running.remove(0);
        assert_eq!(running.step, Step::Ci);
        assert_eq!(running.issue.pr.unwrap().number, 101);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(world.github.writes().len(), 1, "CI has to pass again");
        world
            .github
            .edit(1, |issue| issue.pull_requests[0].ci = CiStatus::Success);
        eventually("the merge", || world.github.writes().len() == 2).await;
        assert_eq!(world.github.writes()[1], merge_write(101, "abc123+main"));
    }

    #[tokio::test]
    async fn a_stacked_pr_is_retargeted_once_the_one_below_merged() {
        let mut stacked = issue(2, "owner");
        stacked.assignees = vec!["owner".to_owned()];
        let mut pr = green_pr(102);
        pr.base_branch = "feat/one".to_owned();
        stacked.pull_requests = vec![pr];
        let world =
            World::launched("retarget", vec![merged_by_owner(), stacked], |_| Vec::new()).await;
        eventually("the retarget", || !world.github.writes().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            world.github.writes(),
            [Write::Retarget {
                pr: 102,
                base: "main".to_owned()
            }]
        );
    }

    #[tokio::test]
    async fn a_kept_worktree_item_goes_once_the_worktree_is_gone() {
        let world = World::new(
            "merge-dirty-gone",
            vec![merged_by_owner()],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w")
                .with_worktree("feat/one")
                .dirty("feat/one"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        eventually("the report", || !world.reasons().is_empty()).await;
        world.workspace.clean("feat/one");
        eventually("the item to go", || world.reasons().is_empty()).await;
        assert!(!world.workspace.has_worktree("feat/one"));
    }

    #[tokio::test]
    async fn a_kept_worktree_item_goes_for_every_issue_the_pr_closed() {
        let mut twin = merged_by_owner();
        twin.number = 2;
        let world = World::new(
            "merge-dirty-twin",
            vec![merged_by_owner(), twin],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w")
                .with_worktree("feat/one")
                .dirty("feat/one"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        eventually("both reports", || world.reasons().len() == 2).await;
        world.workspace.clean("feat/one");
        eventually("both items to go", || world.reasons().is_empty()).await;
    }

    /// #`number`, approved, with green PR `100 + number` on a branch of its own.
    fn with_approved_pr(number: u64) -> Issue {
        let mut approved = issue(number, "owner");
        approved.labels = vec![picker::AUTO_MERGE.to_owned()];
        approved.assignees = vec!["owner".to_owned()];
        approved.pull_requests = vec![green_pr(100 + number)];
        approved
    }

    /// Records a step of #1 that ended with `outcome`, or an unfinished one.
    fn log_step(log: &str, step: Step, session: Option<&str>, outcome: Option<StepOutcome>) {
        let mut store = Store::open_shared_memory(log).unwrap();
        let new = NewStep {
            issue: 1,
            step,
            attempt: store.next_attempt(1, step).unwrap(),
            session_id: session.map(str::to_owned),
            worktree: Some("C:/w/issue-101".into()),
            branch: Some("issue/101".to_owned()),
            started_at: 1,
        };
        store.set_running(1, "M1").unwrap();
        let row = store.start_step(&new).unwrap();
        if let Some(outcome) = outcome {
            store.end_step(row, 2, outcome).unwrap();
            if outcome != StepOutcome::Done {
                // Such a step ended the issue.
                store.set_ended(1).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_merge_puts_the_next_approved_pr_behind_so_it_is_updated_first() {
        let world = World::launched(
            "two-approved",
            vec![with_approved_pr(1), with_approved_pr(2)],
            |_| Vec::new(),
        )
        .await;
        eventually("two writes", || world.github.writes().len() >= 2).await;
        let writes = world.github.writes();
        assert_eq!(writes[0], merge_write(101, "abc123"));
        assert!(
            matches!(writes[1], Write::UpdateBranch { pr: 102, .. }),
            "{writes:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_retarget_is_tried_again_at_the_next_read() {
        let mut stacked = issue(2, "owner");
        stacked.assignees = vec!["owner".to_owned()];
        let mut pr = green_pr(102);
        pr.base_branch = "feat/one".to_owned();
        stacked.pull_requests = vec![pr];
        let world = World::new(
            "retarget-again",
            vec![merged_by_owner(), stacked],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.github.fail_retargets(1);
        world.driver.send(start("M1")).await.unwrap();
        eventually("the second try", || world.github.writes().len() == 2).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(world.github.writes().len(), 2, "done once it worked");
    }

    #[tokio::test]
    async fn a_handed_back_pr_does_not_merge_when_its_new_round_ends_before_the_review() {
        let log = "round-ends-early";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Ci, None, Some(StepOutcome::Done));
        let mut back = with_approved_pr(1);
        back.assignees.clear();
        let world = World::new(
            log,
            vec![back],
            |_| Vec::new(),
            FakeWorkspace::failing("no space left"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        world.until_last_step(1, StepOutcome::Failed).await;
        assert_eq!(world.steps(1).last().unwrap().0, Step::Review);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(world.github.writes().is_empty(), "its review never ran");
        assert_eq!(world.reasons().len(), 1);
    }

    #[tokio::test]
    async fn a_pause_before_an_interrupted_issue_shows_keeps_it_for_the_next_start() {
        let log = "restart-pause";
        let mut store = Store::open_shared_memory(log).unwrap();
        store.save_state(&running_on("M1")).unwrap();
        log_step(log, Step::Review, Some("s-review"), None);
        let mut claimed = with_approved_pr(1);
        claimed.labels.clear();
        let github = Arc::new(FakeGithub::with("M1", vec![claimed]));
        github.slow_reads(Duration::from_millis(100));
        let runner = Arc::new(FakeRunner::scripted(vec![review_ok()]));
        let driver = super::start(
            Store::open_shared_memory(log).unwrap(),
            Arc::clone(&github),
            Arc::clone(&runner),
            Arc::new(FakeWorkspace::new("C:/w")),
            test_config(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        driver.send(Command::Pause).await.unwrap();
        assert_eq!(driver.state().run_state, RunState::Paused);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(runner.calls().is_empty());

        driver.send(start("M1")).await.unwrap();
        eventually("the review", || !runner.calls().is_empty()).await;
        assert_eq!(runner.calls()[0].resume.as_deref(), Some("s-review"));
    }

    #[tokio::test]
    async fn a_hand_back_right_after_a_stop_waits_for_the_session_to_end() {
        let world = World::launched("back-at-once", vec![issue(1, "owner")], |github| {
            vec![
                until_killed("s1"),
                opens_pr(github, 1, CiStatus::Success),
                review_ok(),
            ]
        })
        .await;
        eventually("the session", || !world.runner.calls().is_empty()).await;
        world
            .driver
            .send(Command::Stop { issue: None })
            .await
            .unwrap();
        world.driver.hand_back(1).await.unwrap();
        assert!(world.reasons().is_empty());
        assert!(world.assignees(1).await.is_empty(), "not claimed again");
        world.driver.send(start("M1")).await.unwrap();
        world.until_last_step(1, StepOutcome::Done).await;
        assert_eq!(world.runner.calls()[1].resume.as_deref(), Some("s1"));
    }

    #[tokio::test]
    async fn a_stopped_fix_ci_session_goes_on_after_the_hand_back() {
        let log = "back-fix-ci";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Ci, Some("s-fix"), Some(StepOutcome::Killed));
        let mut back = with_approved_pr(1);
        back.assignees.clear();
        let world = World::new(
            log,
            vec![back],
            |_| vec![Script::Outcome(completed("s-fix"))],
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        eventually("the merge", || !world.github.writes().is_empty()).await;
        let calls = world.runner.calls();
        assert_eq!(calls[0].resume.as_deref(), Some("s-fix"));
        assert_eq!(calls[0].prompt, STOPPED_PROMPT);
    }

    #[tokio::test]
    async fn a_failed_ci_step_goes_on_with_the_owners_comments_after_the_hand_back() {
        let log = "back-ci-failed";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Ci, Some("s-fix"), Some(StepOutcome::Failed));
        let mut back = with_approved_pr(1);
        back.assignees.clear();
        back.pull_requests[0].ci = CiStatus::Failure;
        let world = World::new(
            log,
            vec![back],
            |_| vec![Script::Outcome(completed("s-new"))],
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        eventually("the session", || !world.prompts().is_empty()).await;
        assert_eq!(
            world.prompts()[0],
            format!("/afterhours:review 101\n\n{HANDED_BACK_NOTE}")
        );
    }

    #[tokio::test]
    async fn an_approved_pr_stopped_at_green_ci_merges_only_after_a_review_read_the_comments() {
        for (log, outcome) in [
            ("back-ci-killed", StepOutcome::Killed),
            ("back-ci-green", StepOutcome::Failed),
        ] {
            let _keep = Store::open_shared_memory(log).unwrap();
            log_step(log, Step::Review, Some("s"), Some(StepOutcome::Done));
            log_step(log, Step::Ci, None, Some(outcome));
            let mut back = with_approved_pr(1);
            back.assignees.clear();
            let world = World::new(
                log,
                vec![back],
                |_| vec![review_ok()],
                FakeWorkspace::new("C:/w"),
            )
            .await;
            world.driver.send(start("M1")).await.unwrap();
            eventually("the merge", || !world.github.writes().is_empty()).await;
            assert_eq!(
                world.prompts(),
                [format!("/afterhours:review 101\n\n{HANDED_BACK_NOTE}")]
            );
        }
    }

    /// The driver after a restart while the pipeline ran, with the run log named `log`.
    async fn restarted(
        log: &str,
        issues: Vec<Issue>,
        scripts: impl FnOnce(&Arc<FakeGithub>) -> Vec<Script>,
    ) -> World {
        Store::open_shared_memory(log)
            .unwrap()
            .save_state(&running_on("M1"))
            .unwrap();
        World::new(log, issues, scripts, FakeWorkspace::new("C:/w")).await
    }

    #[tokio::test]
    async fn a_restart_during_the_setup_keeps_a_stacked_issues_base() {
        let log = "restart-stacked";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Implement, None, None);
        let mut stacked = issue(1, "owner");
        stacked.blocked_by = vec![Relation {
            number: 2,
            open: true,
        }];
        let mut blocker = with_approved_pr(2);
        blocker.labels.clear();
        blocker.pull_requests[0].head_branch = "feat/two".to_owned();
        let world = restarted(log, vec![stacked, blocker], |github| {
            vec![opens_pr(github, 1, CiStatus::Success), review_ok()]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        assert_eq!(world.workspace.calls()[0].2, "origin/feat/two");
        let prompt = &world.prompts()[0];
        assert!(prompt.contains("against `feat/two`"), "{prompt}");
        assert!(!prompt.contains("earlier run"), "{prompt}");
        assert_eq!(world.steps(1).len(), 3, "in the same row");
    }

    #[tokio::test]
    async fn a_restart_during_the_setup_keeps_the_session_of_an_answered_question() {
        let log = "restart-answered";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Implement, Some("s1"), Some(StepOutcome::Stopped));
        log_step(log, Step::Implement, None, None);
        let world = restarted(log, vec![issue(1, "owner")], |github| {
            vec![opens_pr(github, 1, CiStatus::Success), review_ok()]
        })
        .await;
        world.until_last_step(1, StepOutcome::Done).await;
        let calls = world.runner.calls();
        assert_eq!(calls[0].resume.as_deref(), Some("s1"));
        assert_eq!(calls[0].prompt, ANSWERED_PROMPT);
    }

    #[tokio::test]
    async fn a_restart_before_a_handed_back_fix_ci_session_goes_on_still_reads_the_comments() {
        let log = "restart-back-fix";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Ci, Some("s-fix"), Some(StepOutcome::Killed));
        log_step(log, Step::Ci, None, None);
        let world = restarted(log, vec![with_approved_pr(1)], |_| {
            vec![Script::Outcome(completed("s-fix"))]
        })
        .await;
        eventually("the merge", || !world.github.writes().is_empty()).await;
        assert_eq!(world.runner.calls()[0].resume.as_deref(), Some("s-fix"));
        assert_eq!(world.prompts()[0], STOPPED_PROMPT);
    }

    #[tokio::test]
    async fn a_restart_during_a_later_ci_wait_is_no_hand_back() {
        let log = "restart-second-wait";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Review, Some("s"), Some(StepOutcome::Done));
        log_step(log, Step::Ci, Some("s-fix"), Some(StepOutcome::Done));
        log_step(log, Step::Ci, None, None);
        let mut red = with_approved_pr(1);
        red.pull_requests[0].ci = CiStatus::Failure;
        let world = restarted(log, vec![red], |github| {
            vec![pushes_fix(github, 1, "h2", CiStatus::Success)]
        })
        .await;
        eventually("the session", || !world.prompts().is_empty()).await;
        assert_eq!(world.prompts()[0], "/afterhours:fix-ci 101");
    }

    #[tokio::test]
    async fn a_question_asked_right_before_a_restart_is_a_question_not_a_failure() {
        let log = "restart-asked";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Implement, Some("s1"), None);
        let mut asked = issue(1, "owner");
        asked.labels = vec![picker::NEEDS_DESIGN.to_owned()];
        let world = restarted(log, vec![asked], |_| Vec::new()).await;
        world.until_last_step(1, StepOutcome::Stopped).await;
        wait_until(&world.driver, |state| !state.needs_you.is_empty()).await;
        assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
        assert!(world.assignees(1).await.is_empty(), "the answer is awaited");
        assert!(world.runner.calls().is_empty());
        assert_eq!(world.failures(), 0);
    }

    #[test]
    fn a_stop_for_an_issue_that_no_longer_runs_stops_nothing() {
        let mut state = with_running_issue(running_on("M1"));
        let before = state.clone();
        assert!(matches!(
            apply(&mut state, Command::Stop { issue: Some(99) }),
            Err(CommandError::Rejected(_))
        ));
        assert_eq!(state, before);
        let running = before.running[0].issue.number;
        apply(
            &mut state,
            Command::Stop {
                issue: Some(running),
            },
        )
        .unwrap();
        assert_eq!(state.run_state, RunState::Running, "the pipeline goes on");
        assert_eq!(state.milestones[0].hand_back, [running]);
    }

    #[test]
    fn the_same_flag_is_listed_once_and_brought_up_to_date() {
        let mut state = running_on("M1");
        let kept = |title: &str| Event::WorktreeKept {
            issue: IssueRef::new(1, title, "https://github.com/o/r/issues/1"),
            reason: "the worktree has uncommitted changes".to_owned(),
        };
        apply_event(&mut state, &mut 0, kept("Old title"));
        apply_event(&mut state, &mut 0, kept("New title"));
        assert_eq!(state.needs_you.len(), 1);
        assert_eq!(state.needs_you[0].issue.title, "New title");
        // It would come back at the next read.
        let dismiss = Command::Dismiss {
            issue: 1,
            kind: NeedsYouKind::WorktreeKept,
        };
        state.milestones[0].open_issues = vec![1];
        assert!(apply(&mut state, dismiss.clone()).is_err());
        let mut paused = state.clone();
        paused.run_state = RunState::Paused;
        apply(&mut paused, dismiss.clone()).unwrap();
        assert!(paused.needs_you.is_empty(), "nothing looks at it meanwhile");
        // Another reason replaces the old one.
        let other = Event::WorktreeKept {
            issue: IssueRef::new(1, "New title", "https://github.com/o/r/issues/1"),
            reason: "it has commits the PR does not".to_owned(),
        };
        apply_event(&mut state, &mut 0, other);
        assert_eq!(state.needs_you.len(), 1);
        assert!(state.needs_you[0].reason.contains("commits"));
        // Another milestone runs: nothing looks at that worktree any more.
        state.milestones[0].open_issues.clear();
        apply(&mut state, dismiss).unwrap();
        assert!(state.needs_you.is_empty());
    }

    #[test]
    fn a_hand_back_says_why_the_driver_could_not_take_the_issue() {
        let mut state = running_on("M1");
        let why = |state: &DashboardState, issue| not_returnable(state, issue).unwrap();
        assert!(why(&state, 1).contains("not been read"));
        let waiting = IssueRef {
            pr: Some(PrLink {
                number: 12,
                url: "https://github.com/o/r/pull/12".to_owned(),
            }),
            ..issue_ref(3)
        };
        let idea = IssueRef {
            note: Some("labelled idea".to_owned()),
            ..issue_ref(4)
        };
        let groups = Groups {
            ready_next: vec![issue_ref(1)],
            waiting_for_merge: vec![waiting],
            not_queued: vec![idea, issue_ref(5)],
            done: vec![issue_ref(6)],
            open: vec![1, 3, 4, 5],
            hand_back: vec![5],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M1", groups, 50));
        assert_eq!(not_returnable(&state, 1), None, "it is queued already");
        assert_eq!(not_returnable(&state, 5), None);
        assert!(why(&state, 3).contains("never worked on #3"));
        assert!(why(&state, 4).contains("labelled idea"));
        assert!(why(&state, 6).contains("closed"));
        assert!(why(&state, 12).contains("PR of issue #3"));
        assert!(why(&state, 99).contains("not an open issue of a queued milestone (M1)"));
    }
    #[tokio::test]
    async fn a_branch_name_used_again_gets_its_own_worktree_removed() {
        // #1's PR merged long ago from feat/one; #2 uses the same branch name.
        let mut second = issue(2, "owner");
        second.assignees = vec!["owner".to_owned()];
        let mut pr = green_pr(102);
        pr.head_branch = "feat/one".to_owned();
        second.pull_requests = vec![pr];
        let world = World::new(
            "branch-again",
            vec![merged_by_owner(), second],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w").with_worktree("feat/one"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        wait_until(&world.driver, |state| {
            state.milestones[0].synced_at.is_some()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(world.workspace.has_worktree("feat/one"), "it is #2's");

        world.github.edit(2, |issue| {
            issue.open = false;
            issue.pull_requests[0].state = PrState::Merged;
        });
        eventually("the removal", || !world.workspace.has_worktree("feat/one")).await;
        assert_eq!(
            world.workspace.removed(),
            [("feat/one".to_owned(), "abc123".to_owned())]
        );
    }

    #[test]
    fn an_open_issue_keeps_the_worktree_of_its_branch() {
        let merged = merged_by_owner();
        let pr = &merged.pull_requests[0];
        let mut log = LastSteps::new();
        assert!(left_over(std::slice::from_ref(&merged), &log, pr));
        log.insert(
            3,
            StepRecord {
                id: 1,
                issue: 3,
                step: Step::Implement,
                attempt: 1,
                session_id: None,
                worktree: None,
                branch: Some(pr.head_branch.clone()),
                started_at: 1,
                ended_at: None,
                outcome: None,
                talked_to: None,
            },
        );
        let mut open = issue(3, "owner");
        assert!(!left_over(&[merged.clone(), open.clone()], &log, pr));
        open.open = false;
        assert!(left_over(&[merged.clone(), open], &log, pr));
    }

    // Several issues at once, several milestones, and the owner's messages.

    impl World {
        async fn parallel(&self, issues: u32) {
            let command = Command::SetParallel { issues };
            self.driver.send(command).await.unwrap();
        }

        async fn until_running(&self, numbers: &[u64]) {
            wait_until(&self.driver, |state| {
                let mut on: Vec<u64> = state.running.iter().map(|r| r.issue.number).collect();
                on.sort_unstable();
                on == numbers
            })
            .await;
        }

        /// The issue each session so far worked on, in order.
        fn session_issues(&self) -> Vec<String> {
            let folder = |call: runner::fake::Call| {
                let issue = call.transcript.parent().unwrap().file_name().unwrap();
                issue.to_string_lossy().into_owned()
            };
            self.runner.calls().into_iter().map(folder).collect()
        }
    }

    fn of_milestone(number: u64, milestone: &str) -> Issue {
        Issue {
            milestone: Some(milestone.to_owned()),
            ..issue(number, "owner")
        }
    }

    #[tokio::test]
    async fn as_many_issues_run_at_once_as_the_owner_allows() {
        let issues = vec![issue(1, "owner"), issue(2, "owner"), issue(3, "owner")];
        let world = World::launched("two-at-once", issues, |_| {
            vec![until_killed("s1"), until_killed("s2"), until_killed("s3")]
        })
        .await;
        world.until_running(&[1]).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        world.until_running(&[1]).await;
        // A higher limit takes effect at once.
        world.parallel(2).await;
        world.until_running(&[1, 2]).await;
        eventually("both sessions", || world.runner.calls().len() == 2).await;

        // One is stopped: the other goes on, and the place is used again.
        let stop = Command::Stop { issue: Some(1) };
        world.driver.send(stop).await.unwrap();
        world.until_running(&[2, 3]).await;
        assert_eq!(world.driver.state().run_state, RunState::Running);
        assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
        eventually("#1's kill", || {
            world
                .steps(1)
                .last()
                .is_some_and(|s| s.2 == Some(StepOutcome::Killed))
        })
        .await;
        assert_eq!(world.steps(2).last().unwrap().2, None);

        // A stop of everything ends both.
        let stop = Command::Stop { issue: None };
        world.driver.send(stop).await.unwrap();
        for number in [2, 3] {
            eventually("the kills", || {
                world
                    .steps(number)
                    .last()
                    .is_some_and(|s| s.2 == Some(StepOutcome::Killed))
            })
            .await;
        }
        assert_eq!(world.driver.state().run_state, RunState::Stopped);
        assert_eq!(world.reasons().len(), 3);
    }

    #[tokio::test]
    async fn queued_milestones_run_side_by_side_or_one_after_the_other() {
        let scripts = |_: &Arc<FakeGithub>| vec![until_killed("a"), until_killed("b")];
        for (log, parallel, running) in [("side", 2, vec![1, 5]), ("after", 1, vec![1])] {
            let world = World::new(
                log,
                vec![issue(1, "owner"), issue(2, "owner")],
                scripts,
                FakeWorkspace::new("C:/w"),
            )
            .await;
            world.github.set("M2", vec![of_milestone(5, "M2")]);
            world.parallel(parallel).await;
            world.driver.send(queue("M1")).await.unwrap();
            world.driver.send(queue("M2")).await.unwrap();
            wait_until(&world.driver, |state| {
                state.milestones.iter().all(|m| m.synced_at.is_some())
            })
            .await;
            assert!(world.runner.calls().is_empty(), "queueing starts nothing");
            let go = Command::Start { milestone: None };
            world.driver.send(go).await.unwrap();
            world.until_running(&running).await;
        }
    }

    #[tokio::test]
    async fn the_next_milestone_takes_over_when_the_first_has_nothing_ready() {
        let mut closed = issue(1, "owner");
        closed.open = false;
        let world = World::launched("next-milestone", vec![closed], |github| {
            vec![opens_pr(github, 5, CiStatus::Success), review_ok()]
        })
        .await;
        world.github.set("M2", vec![of_milestone(5, "M2")]);
        wait_until(&world.driver, |s| !s.milestones[0].done.is_empty()).await;
        world.driver.send(queue("M2")).await.unwrap();
        world.until_last_step(5, StepOutcome::Done).await;
        let state = world.driver.state();
        assert_eq!(state.queue(), ["M1", "M2"], "a finished one stays");
    }

    #[tokio::test]
    async fn a_milestone_github_cannot_read_does_not_hold_the_others() {
        let world = World::new(
            "one-unreadable",
            vec![issue(1, "owner")],
            |_| vec![until_killed("s")],
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.driver.send(queue("gone")).await.unwrap();
        world.driver.send(start("M1")).await.unwrap();
        world.until_running(&[1]).await;
        wait_until(&world.driver, |s| s.milestones[0].github_error.is_some()).await;
    }

    #[tokio::test]
    async fn a_restart_goes_on_with_every_running_issue() {
        let log = "restart-both";
        let mut store = Store::open_shared_memory(log).unwrap();
        let mut state = running_on("M1");
        state.parallel = 2;
        store.save_state(&state).unwrap();
        for issue in [1, 2] {
            store.set_running(issue, "M1").unwrap();
            store
                .start_step(&NewStep {
                    issue,
                    step: Step::Review,
                    attempt: 1,
                    session_id: Some(format!("s{issue}")),
                    worktree: None,
                    branch: Some(format!("issue/{issue}")),
                    started_at: 1,
                })
                .unwrap();
        }
        let mut issues = vec![with_approved_pr(1), with_approved_pr(2), issue(3, "owner")];
        issues[1].labels.clear();
        let world = World::new(
            log,
            issues,
            |_| vec![until_killed("s1"), until_killed("s2")],
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.until_running(&[1, 2]).await;
        eventually("both sessions", || world.runner.calls().len() == 2).await;
        let mut resumed: Vec<_> = world.runner.calls().into_iter().map(|c| c.resume).collect();
        resumed.sort();
        assert_eq!(resumed, [Some("s1".to_owned()), Some("s2".to_owned())]);
    }

    #[tokio::test]
    async fn an_interrupted_issue_of_a_removed_milestone_still_finishes() {
        let log = "restart-unqueued";
        let mut store = Store::open_shared_memory(log).unwrap();
        store.save_state(&running_on("M2")).unwrap();
        log_step(log, Step::Review, Some("s"), None);
        let mut own = with_approved_pr(1);
        own.labels.clear();
        let world = World::new(
            log,
            vec![own, issue(3, "owner")],
            |_| vec![review_ok()],
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.github.set("M2", Vec::new());
        world.until_last_step(1, StepOutcome::Done).await;
        assert_eq!(world.session_issues(), ["1"], "nothing new of M1 starts");
        assert_eq!(store.running().unwrap(), []);
    }

    #[tokio::test]
    async fn no_new_issue_starts_while_a_session_waits_for_the_usage_limit() {
        let world = World::new(
            "limit-holds",
            vec![issue(1, "owner"), issue(2, "owner")],
            |_| {
                vec![Script::Outcome(runner::Outcome {
                    session_id: Some("s1".to_owned()),
                    end: End::UsageLimit {
                        resets_at: Some(now_unix() + 3600),
                    },
                })]
            },
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        wait_until(&world.driver, |state| {
            let first = state.running.first();
            first.is_some_and(|r| r.waiting_for_limit_until.is_some())
        })
        .await;
        world.parallel(2).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        world.until_running(&[1]).await;
    }

    #[tokio::test]
    async fn an_answer_goes_to_the_session_that_asked_and_not_on_github() {
        let world = World::launched("reply", vec![issue(1, "owner")], |github| {
            let asked = Arc::clone(github);
            vec![
                Script::Then(
                    completed("s-ask"),
                    Box::new(move || {
                        asked.edit(1, |issue| {
                            issue.assignees.clear();
                            issue.comment_count += 2;
                        });
                        let question = "Red or **blue**?\n\n<!-- afterhours -->";
                        asked.add_comment(1, "owner", question);
                        asked.add_comment(1, "someone", "Blue!");
                    }),
                ),
                opens_pr(github, 1, CiStatus::Success),
                review_ok(),
            ]
        })
        .await;
        world.until_last_step(1, StepOutcome::Stopped).await;
        let question = world.driver.state().needs_you[0].question.clone();
        assert_eq!(question.as_deref(), Some("Red or **blue**?"));

        for bad in [" \n ".to_owned(), "x".repeat(MAX_REPLY + 1)] {
            assert!(world.driver.reply(1, &bad).await.is_err());
            assert!(world.driver.talk(1, &bad).await.is_err());
        }
        // GitHub cannot take the issue back: the session never gets that text.
        world.github.fail_hand_backs(Some("502"));
        assert!(matches!(
            world.driver.reply(1, "Green").await,
            Err(CommandError::Github(_))
        ));
        assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
        world.github.fail_hand_backs(None);

        world.driver.reply(1, " Blue, please. ").await.unwrap();
        world.until_last_step(1, StepOutcome::Done).await;
        let calls = world.runner.calls();
        assert_eq!(calls[1].resume.as_deref(), Some("s-ask"));
        let expected = format!("{ANSWERED_PROMPT}\n\n{MESSAGE_INTRO}\n\nBlue, please.");
        assert_eq!(calls[1].prompt, expected);
        assert_eq!(calls[1].says, ["Blue, please."]);
        assert!(!calls[2].prompt.contains("Blue"), "one session gets it");
        assert!(world.reasons().is_empty());
    }

    /// The driver with a PR of #1 that waits for the owner after its review session.
    async fn waiting_pr(log: &str, script: Vec<Script>) -> World {
        log_step(log, Step::Review, Some("s-review"), Some(StepOutcome::Done));
        log_step(log, Step::Ci, None, Some(StepOutcome::Done));
        let mut waiting = with_approved_pr(1);
        waiting.labels.clear();
        let world = World::new(log, vec![waiting], |_| script, FakeWorkspace::new("C:/w")).await;
        world.driver.send(start("M1")).await.unwrap();
        wait_until(&world.driver, |state| {
            !state.milestones[0].waiting_for_merge.is_empty()
        })
        .await;
        world
    }

    #[tokio::test]
    async fn a_message_about_a_waiting_pr_goes_to_its_next_review() {
        let _keep = Store::open_shared_memory("reply-pr").unwrap();
        let world = waiting_pr("reply-pr", vec![review_ok()]).await;
        world.driver.reply(1, "Rename it").await.unwrap();
        eventually("the review", || !world.prompts().is_empty()).await;
        assert!(world.prompts()[0].starts_with("/afterhours:review 101\n"));
        assert!(world.prompts()[0].ends_with("Rename it"));
    }

    #[tokio::test]
    async fn a_running_session_gets_the_owners_words_and_goes_on() {
        let world = World::launched("talk-running", vec![issue(1, "owner")], |_| {
            vec![Script::UntilTold(completed("s")), until_killed("s2")]
        })
        .await;
        eventually("the session", || !world.prompts().is_empty()).await;
        assert!(world.driver.reply(1, "hi").await.is_err(), "it runs");
        assert!(world.driver.open_terminal(1).await.is_err(), "it runs");
        world.driver.talk(1, " Use tabs ").await.unwrap();
        eventually("the end of the turn", || !world.runner.told().is_empty()).await;
        assert_eq!(world.runner.told(), [format!("{LIVE_INTRO}\n\nUse tabs")]);
        assert!(world.driver.state().talks.is_empty(), "its own run");
    }

    #[tokio::test]
    async fn an_issue_that_waits_for_ci_has_no_session_to_talk_to() {
        let world = World::launched("talk-ci", vec![issue(1, "owner")], |github| {
            vec![opens_pr(github, 1, CiStatus::Pending), review_ok()]
        })
        .await;
        wait_until(&world.driver, |state| {
            state.running.first().is_some_and(|r| r.step == Step::Ci)
        })
        .await;
        let refused = world.driver.talk(1, "hi").await.unwrap_err();
        assert!(refused.to_string().contains("waits for CI"), "{refused}");
    }

    #[tokio::test]
    async fn a_talk_answers_only_then_continue_goes_on_in_that_session() {
        let world = asked_then("talk", |github| {
            vec![
                Script::UntilTold(completed("s-ask")),
                opens_pr(github, 1, CiStatus::Success),
                review_ok(),
            ]
        })
        .await;
        // Talking needs no running pipeline.
        world.driver.send(Command::Pause).await.unwrap();
        world.driver.talk(1, "What does B break?").await.unwrap();
        eventually("the answer", || world.prompts().len() == 2).await;
        let call = &world.runner.calls()[1];
        assert_eq!(call.resume.as_deref(), Some("s-ask"));
        assert_eq!(call.prompt, format!("{TALK_INTRO}\n\nWhat does B break?"));
        assert_eq!(call.cwd, Path::new("C:/w/issue-1-issue-1"));
        assert!(call.transcript.ends_with("1/implement-1.jsonl"));
        let talk = world.driver.state().talks[0].clone();
        assert_eq!(talk.transcript, "/api/transcripts/1/implement-1.jsonl");

        // Nothing else happens to the issue, and the next message joins the talk.
        let refused = world.driver.reply(1, "Go").await.unwrap_err();
        assert!(refused.to_string().contains("still answers"), "{refused}");
        world.driver.talk(1, "And A?").await.unwrap();
        wait_until(&world.driver, |state| state.talks.is_empty()).await;
        assert_eq!(world.runner.told(), [format!("{TALK_INTRO}\n\nAnd A?")]);
        assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION], "still open");
        assert_eq!(world.steps(1).len(), 1, "a talk is no step");

        world.driver.hand_back(1).await.unwrap();
        world.driver.send(start("M1")).await.unwrap();
        world.until_last_step(1, StepOutcome::Done).await;
        let on = &world.runner.calls()[2];
        assert_eq!(on.resume.as_deref(), Some("s-ask"));
        assert_eq!(on.prompt, TALKED_PROMPT);
        assert_eq!(world.runner.calls()[3].resume, None, "the review is fresh");
    }

    #[tokio::test]
    async fn after_a_talk_a_waiting_pr_goes_on_in_the_session_that_knows() {
        let _keep = Store::open_shared_memory("talk-pr").unwrap();
        let script = vec![Script::Outcome(completed("s-review")), until_killed("x")];
        let world = waiting_pr("talk-pr", script).await;
        world.driver.talk(1, "Why this way?").await.unwrap();
        eventually("the answer", || world.prompts().len() == 1).await;
        wait_until(&world.driver, |state| state.talks.is_empty()).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(world.prompts().len(), 1, "it waits for the owner still");

        world.driver.hand_back(1).await.unwrap();
        eventually("the review", || world.prompts().len() == 2).await;
        let on = &world.runner.calls()[1];
        assert_eq!(on.resume.as_deref(), Some("s-review"));
        assert!(on.prompt.starts_with("/afterhours:review 101\n"));
        assert!(on.prompt.ends_with(TALKED_NOTE));
    }

    #[test]
    fn a_failed_issue_goes_on_in_the_session_the_owner_talked_to() {
        let mut last = record(1, Step::Implement, Some(StepOutcome::Failed));
        last.session_id = Some("s1".to_owned());
        let resumes = |last: &StepRecord| {
            let id = |step: &StepRecord| step.session_id.clone();
            start_job(&issue(1, "owner"), Base::Main, Some(last), id).session
        };
        assert_eq!(resumes(&last), None, "a failed session starts again");
        last.talked_to = Some("s1".to_owned());
        assert_eq!(resumes(&last), Some(("s1".to_owned(), Some(TALKED_PROMPT))));
        // A review session learns that it has to open a new PR.
        last.step = Step::Review;
        assert_eq!(resumes(&last), Some(("s1".to_owned(), None)));
    }

    #[tokio::test]
    async fn a_message_a_cut_off_session_did_not_read_goes_to_the_next() {
        let limit = |id: &str| runner::Outcome {
            session_id: Some(id.to_owned()),
            end: End::UsageLimit {
                resets_at: Some(now_unix() + 1),
            },
        };
        let world = World::launched("talk-cut-off", vec![issue(1, "owner")], |_| {
            let killed = runner::Outcome {
                session_id: Some("s".to_owned()),
                end: End::Killed,
            };
            vec![
                Script::UntilTold(limit("s")),
                Script::UntilTold(killed),
                Script::Outcome(completed("s")),
            ]
        })
        .await;
        eventually("the session", || !world.prompts().is_empty()).await;
        world.driver.talk(1, "Use A").await.unwrap();
        eventually("the reset", || world.prompts().len() == 2).await;
        let told = |words: &str| format!("\n\n{MESSAGE_INTRO}\n\n{words}");
        assert_eq!(
            world.prompts()[1],
            format!("{LIMIT_RESET_PROMPT}{}", told("Use A"))
        );
        world.driver.talk(1, "And B").await.unwrap();
        world.until_last_step(1, StepOutcome::Killed).await;
        world.driver.hand_back(1).await.unwrap();
        eventually("the next session", || world.prompts().len() == 3).await;
        assert_eq!(
            world.prompts()[2],
            format!("{STOPPED_PROMPT}{}", told("And B"))
        );
    }

    #[tokio::test]
    async fn an_answer_is_kept_when_only_half_of_its_hand_back_worked() {
        let world = asked("reply-half").await;
        // The label is off, the owner's assignment stays: whether it does or not is unknown.
        world.github.fail_hand_backs(Some("502"));
        assert!(world.driver.reply(1, "Blue").await.is_err());
        let kept = Store::open_shared_memory("reply-half")
            .unwrap()
            .take_messages(1, 1)
            .unwrap();
        assert_eq!(kept, ["Blue"]);
    }

    #[tokio::test]
    async fn nobody_talks_in_a_worktree_that_is_gone_or_to_an_interrupted_issue() {
        let world = asked("talk-gone").await;
        world.runner.lose_worktrees();
        let gone = world.driver.talk(1, "hi").await.unwrap_err().to_string();
        assert!(gone.contains("the worktree is gone"), "{gone}");
        assert!(world.driver.state().talks.is_empty());
        let mut log = Store::open_shared_memory("talk-gone").unwrap();
        assert_eq!(log.last_steps().unwrap()[&1].talked_to, None);
        log.set_running(1, "M1").unwrap();
        let on = world.driver.talk(1, "hi").await.unwrap_err().to_string();
        assert!(on.contains("goes on by itself"), "{on}");
        assert!(world.driver.reads.busy().is_empty());
    }

    #[test]
    fn a_note_of_a_decision_is_no_question() {
        let by_owner = |body: &str| CommentText {
            author: Some("owner".to_owned()),
            body: format!("{body}\n\n{}", plugin::MARK),
        };
        let mut comments = vec![
            by_owner("Red or blue?"),
            by_owner(&format!("{DECIDED} red")),
        ];
        let asked = question_of(&comments, "owner", 2);
        assert_eq!(asked.as_deref(), Some("Red or blue?"));
        comments.remove(0);
        assert_eq!(question_of(&comments, "owner", 1), None);
    }

    #[tokio::test]
    async fn a_stop_ends_the_answer_and_leaves_the_rest() {
        for (log, all) in [("talk-stop", false), ("talk-stop-all", true)] {
            let world = asked_then(log, |_| vec![until_killed("s-ask")]).await;
            world.driver.talk(1, "hi").await.unwrap();
            wait_until(&world.driver, |state| !state.talks.is_empty()).await;
            eventually("the session", || world.prompts().len() == 2).await;
            let issue = (!all).then_some(1);
            world.driver.send(Command::Stop { issue }).await.unwrap();
            wait_until(&world.driver, |state| state.talks.is_empty()).await;
            assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
        }
    }

    #[tokio::test]
    async fn an_issue_waits_while_its_session_is_open_in_a_terminal() {
        let world = asked_then("talk-terminal", |_| vec![until_killed("s-ask")]).await;
        world.driver.open_terminal(1).await.unwrap();
        eventually("the window", || !world.runner.terminals().is_empty()).await;
        let opened = world.runner.terminals().remove(0);
        assert_eq!(opened.0, "s-ask");
        assert_eq!(opened.1, Path::new("C:/w/issue-1-issue-1"));
        assert!(world.driver.state().talks[0].terminal);
        let stop = Command::Stop { issue: Some(1) };
        for refused in [
            world.driver.hand_back(1).await,
            world.driver.talk(1, "hi").await,
            world.driver.open_terminal(1).await,
            world.driver.send(stop).await,
        ] {
            let reason = refused.unwrap_err().to_string();
            assert!(reason.contains("close that window"), "{reason}");
        }
        world.runner.close_terminal();
        wait_until(&world.driver, |state| state.talks.is_empty()).await;
        world.driver.hand_back(1).await.unwrap();
        eventually("the session", || world.prompts().len() == 2).await;
        assert_eq!(world.prompts()[1], TALKED_PROMPT);
    }

    #[tokio::test]
    async fn an_issue_no_session_worked_on_has_nothing_to_talk_to() {
        let world = World::new(
            "talk-none",
            vec![issue(1, "owner")],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w"),
        )
        .await;
        assert!(world.driver.talk(1, "hi").await.is_err());
        assert!(world.driver.state().talks.is_empty());
        assert!(world.driver.reads.busy().is_empty(), "it can still start");
    }

    #[test]
    fn a_talk_that_does_not_end_by_itself_says_why() {
        let done = End::Completed {
            result: String::new(),
        };
        assert_eq!(talk_note(&done, 0), None);
        let failed = |error: &str| End::Failed {
            exit_code: Some(1),
            error: error.to_owned(),
        };
        for (end, says) in [
            (End::Killed, "stopped by you"),
            (End::TimedOut, "timeout"),
            (
                End::UsageLimit {
                    resets_at: Some(700),
                },
                "in 11 min",
            ),
            (End::UsageLimit { resets_at: None }, "later"),
            (failed("boom"), "boom"),
            (failed(NO_CONVERSATION), "Continue starts a new one"),
        ] {
            let note = talk_note(&end, 100).unwrap();
            assert!(note.contains(says), "{note}");
        }
    }

    #[tokio::test]
    async fn an_approved_pr_that_conflicts_gets_one_session_then_merges_or_waits() {
        for (log, resolves) in [("conflict-ok", true), ("conflict-stays", false)] {
            let mut left = with_approved_pr(1);
            left.pull_requests[0].merge_state = MergeState::Dirty;
            let world = World::launched(log, vec![left], |github| {
                let github = Arc::clone(github);
                vec![Script::Then(
                    completed("fix"),
                    Box::new(move || {
                        if resolves {
                            github.edit(1, |issue| {
                                issue.pull_requests[0].merge_state = MergeState::Clean;
                                issue.pull_requests[0].head_commit = "merged".to_owned();
                            });
                        }
                    }),
                )]
            })
            .await;
            if resolves {
                eventually("the merge", || !world.github.writes().is_empty()).await;
                assert!(matches!(
                    world.github.writes()[0],
                    Write::Merge { pr: 101, .. }
                ));
            } else {
                wait_until(&world.driver, |state| !state.needs_you.is_empty()).await;
                assert!(world.reasons()[0].contains("conflicts with main"));
                tokio::time::sleep(Duration::from_millis(80)).await;
                assert!(world.github.writes().is_empty());
            }
            assert_eq!(world.prompts(), [conflict_prompt(101)], "one session");
        }
    }

    // What a crash, a lost connection or bad timing must not break.

    #[tokio::test]
    async fn a_stop_the_daemon_did_not_live_to_finish_still_holds_after_the_restart() {
        for (log, issue) in [
            ("stop-crash-pr", with_approved_pr(1)),
            ("stop-crash", issue(1, "owner")),
        ] {
            let mut store = Store::open_shared_memory(log).unwrap();
            let mut state = running_on("M1");
            state.running.push(running(1));
            apply(&mut state, Command::Stop { issue: Some(1) }).unwrap();
            store.save_state(&state).unwrap();
            log_step(log, Step::Ci, None, None);
            let world =
                World::new(log, vec![issue], |_| Vec::new(), FakeWorkspace::new("C:/w")).await;
            eventually("the end", || store.running().unwrap().is_empty()).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(world.assignees(1).await, ["owner"]);
            assert_eq!(world.steps(1), [(Step::Ci, 1, Some(StepOutcome::Killed))]);
            assert!(world.github.writes().is_empty(), "never merged");
            assert!(world.runner.calls().is_empty(), "never started again");
        }
    }

    #[tokio::test]
    async fn a_pr_that_closes_a_running_issue_too_is_not_merged() {
        let mut twin = with_approved_pr(2);
        twin.pull_requests = with_approved_pr(1).pull_requests;
        let mut first = with_approved_pr(1);
        first.assignees.clear();
        let log = "shared-pr";
        let _keep = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Review, Some("s"), None);
        let world = restarted(log, vec![first, twin], |_| vec![until_killed("s")]).await;
        world.parallel(2).await;
        world.until_running(&[1]).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(world.github.writes().is_empty());
        world.until_running(&[1]).await;
    }

    /// The driver after the session of #1 asked something.
    async fn asked(log: &str) -> World {
        asked_then(log, |github| {
            vec![opens_pr(github, 1, CiStatus::Success), review_ok()]
        })
        .await
    }

    /// The same with what the sessions after that do.
    async fn asked_then(log: &str, then: impl FnOnce(&Arc<FakeGithub>) -> Vec<Script>) -> World {
        let world = World::launched(log, vec![issue(1, "owner")], |github| {
            let asked = Arc::clone(github);
            let ask = move || {
                asked.edit(1, |issue| {
                    issue.assignees.clear();
                    issue.comment_count += 1;
                });
                asked.add_comment(1, "owner", "Which one?");
            };
            let mut script = vec![Script::Then(completed("s-ask"), Box::new(ask))];
            script.extend(then(github));
            script
        })
        .await;
        world.until_last_step(1, StepOutcome::Stopped).await;
        world
    }

    #[tokio::test]
    async fn a_reply_goes_through_when_its_connection_is_lost() {
        let world = asked("reply-cut").await;
        {
            let mut reply = std::pin::pin!(world.driver.reply(1, "This one"));
            let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(reply.as_mut().poll(cx)));
            assert!(polled.await.is_pending());
        }
        world.until_last_step(1, StepOutcome::Done).await;
        assert!(world.prompts()[1].ends_with("This one"));
    }

    #[tokio::test]
    async fn the_same_reply_twice_at_once_counts_once() {
        let world = asked("reply-twice").await;
        let (first, second) =
            tokio::join!(world.driver.reply(1, "This"), world.driver.reply(1, "This"));
        assert!(first.is_ok() != second.is_ok(), "{first:?} {second:?}");
        world.until_last_step(1, StepOutcome::Done).await;
        assert_eq!(world.runner.calls()[1].says, ["This"]);
    }

    #[test]
    fn the_worker_takes_no_issue_while_it_is_handed_back() {
        let reads = Arc::new(Reads::default());
        let busy = |number| Busy {
            number,
            milestone: None,
            auto_merge: false,
            merging: false,
            talking: false,
        };
        let held = reads.hold_back(1).unwrap();
        assert!(reads.hold_back(1).is_none(), "once at a time");
        assert!(!reads.take(busy(1)));
        assert!(reads.take(busy(2)));
        assert!(reads.hold_back(2).is_none(), "it runs");
        drop(held);
        let talk = reads.talk(1).unwrap();
        assert!(reads.talk(1).is_none() && !reads.take(busy(1)));
        assert!(reads.hold_back(1).is_none(), "the owner talks to it");
        assert_eq!(reads.busy().len(), 2, "nothing merges or removes it");
        drop(talk);
        assert!(reads.take(busy(1)));
    }

    #[test]
    fn the_question_is_the_sessions_newest_comment() {
        let comment = |author: &str, body: &str| CommentText {
            author: Some(author.to_owned()),
            body: body.to_owned(),
        };
        let comments = [
            comment("owner", "old one <!-- afterhours -->"),
            comment("Owner", "Red or blue?\n\n<!-- afterhours -->"),
            comment("owner", "I am thinking"),
            comment("someone", "Blue <!-- afterhours -->"),
        ];
        let ask = |new| question_of(&comments, "owner", new);
        assert_eq!(ask(3).as_deref(), Some("Red or blue?"));
        assert_eq!(ask(9).as_deref(), Some("Red or blue?"));
        assert_eq!(
            ask(2).as_deref(),
            Some("I am thinking"),
            "a prompt without the mark"
        );
        assert_eq!(ask(1), None, "nobody else asks for the session");
        assert_eq!(ask(0), None);
    }

    #[test]
    fn a_start_is_refused_when_its_milestone_or_its_place_is_gone() {
        let started = |number, milestone: &str, resumed| Event::IssueStarted {
            issue: IssueRef {
                milestone: Some(milestone.to_owned()),
                ..issue_ref(number)
            },
            step: Step::Implement,
            at: 1,
            transcript: None,
            resumed,
        };
        for (number, milestone, resumed, accepted) in [
            (1, "M1", false, true),
            (1, "M2", false, false),
            (1, "M2", true, true),
        ] {
            let mut state = running_on("M1");
            apply_event(&mut state, &mut 0, started(number, milestone, resumed));
            assert_eq!(state.runs(number), accepted, "{milestone} {resumed}");
        }
        let mut full = with_running_issue(running_on("M1"));
        apply_event(&mut full, &mut 0, started(1, "M1", false));
        assert!(!full.runs(1));
        apply_event(&mut full, &mut 0, started(1, "M1", true));
        assert!(full.runs(1));
    }

    #[test]
    fn issues_that_fail_after_the_pause_do_not_count_towards_another() {
        let mut state = running_on("M1");
        state.parallel = 4;
        state.running = [1, 2, 3, 4].map(running).to_vec();
        let mut failures = 0;
        for number in 1..=4 {
            let failed = Ending::Failed("no".to_owned());
            apply_event(&mut state, &mut failures, ended(number, failed));
        }
        let paused = |item: &&NeedsYouItem| item.kind == NeedsYouKind::Paused;
        assert_eq!(state.needs_you.iter().filter(paused).count(), 1);
        assert_eq!(state.needs_you.len(), 5, "each failure is listed");
        assert_eq!(state.run_state, RunState::Paused);
    }

    #[tokio::test]
    async fn a_restart_goes_on_with_all_interrupted_issues_at_a_lower_limit() {
        let log = "restart-lower";
        let mut store = Store::open_shared_memory(log).unwrap();
        log_step(log, Step::Review, Some("s1"), None);
        store.set_running(2, "M1").unwrap();
        let second = NewStep {
            issue: 2,
            step: Step::Review,
            attempt: 1,
            session_id: Some("s2".to_owned()),
            worktree: None,
            branch: Some("issue/102".to_owned()),
            started_at: 1,
        };
        store.start_step(&second).unwrap();
        let world = restarted(log, vec![with_approved_pr(1), with_approved_pr(2)], |_| {
            vec![until_killed("s1"), until_killed("s2")]
        })
        .await;
        assert_eq!(world.driver.state().parallel, 1);
        world.until_running(&[1, 2]).await;
        world.driver.send(Command::Pause).await.unwrap();
        assert_eq!(world.driver.state().run_state, RunState::Pausing);
    }

    #[tokio::test]
    async fn a_milestone_queued_again_is_read_at_once() {
        let config = DriverConfig {
            interval: Duration::from_secs(3600),
            ..test_config()
        };
        let world = World::with_config(
            "queued-again",
            vec![issue(1, "owner")],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w"),
            config,
        )
        .await;
        for _ in 0..3 {
            world.driver.send(queue("M1")).await.unwrap();
            wait_until(&world.driver, |state| {
                state.milestones[0].synced_at.is_some()
            })
            .await;
            let milestone = "M1".to_owned();
            world
                .driver
                .send(Command::Unqueue { milestone })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_stop_before_the_merge_holds_when_the_daemon_ends_at_once() {
        let log = "stop-crash-merge";
        let mut store = Store::open_shared_memory(log).unwrap();
        let mut state = running_on("M1");
        state.running.push(running(1));
        apply(&mut state, Command::Stop { issue: Some(1) }).unwrap();
        store.save_state(&state).unwrap();
        log_step(log, Step::Ci, None, Some(StepOutcome::Done));
        let issues = vec![with_approved_pr(1)];
        let world = World::new(log, issues, |_| Vec::new(), FakeWorkspace::new("C:/w")).await;
        eventually("the end", || store.running().unwrap().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(world.github.writes().is_empty(), "never merged");
        let last = world.steps(1).pop().unwrap();
        assert_eq!((last.0, last.2), (Step::Ci, Some(StepOutcome::Killed)));
    }

    #[tokio::test]
    async fn an_end_the_daemon_did_not_live_to_report_reaches_the_owner() {
        for (log, step, outcome, kind) in [
            (
                "end-failed",
                Step::Review,
                StepOutcome::Failed,
                NeedsYouKind::Failed,
            ),
            (
                "end-asked",
                Step::Implement,
                StepOutcome::Stopped,
                NeedsYouKind::Question,
            ),
        ] {
            let mut store = Store::open_shared_memory(log).unwrap();
            log_step(log, step, Some("s"), Some(outcome));
            store.set_running(1, "M1").unwrap();
            let world = restarted(log, vec![issue(1, "owner")], |_| Vec::new()).await;
            wait_until(&world.driver, |state| !state.needs_you.is_empty()).await;
            assert_eq!(world.driver.state().needs_you[0].kind, kind);
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert!(world.runner.calls().is_empty(), "it waits for the owner");
            assert!(store.running().unwrap().is_empty());
            let asked = kind == NeedsYouKind::Question;
            assert_eq!(world.github.labels_added().len(), usize::from(asked));
            assert_eq!(world.assignees(1).await.is_empty(), asked);
        }
    }

    #[tokio::test]
    async fn a_pause_waits_for_every_interrupted_issue() {
        let log = "restart-pausing";
        let mut store = Store::open_shared_memory(log).unwrap();
        let mut state = running_on("M1");
        state.run_state = RunState::Pausing;
        store.save_state(&state).unwrap();
        // #1 had just asked; #2 was in its review.
        log_step(log, Step::Implement, Some("s1"), None);
        store.set_running(2, "M1").unwrap();
        let second = NewStep {
            issue: 2,
            step: Step::Review,
            attempt: 1,
            session_id: Some("s2".to_owned()),
            worktree: None,
            branch: Some("issue/102".to_owned()),
            started_at: 2,
        };
        store.start_step(&second).unwrap();
        let mut asked = issue(1, "owner");
        asked.labels = vec![picker::NEEDS_DESIGN.to_owned()];
        let mut second = with_approved_pr(2);
        second.labels.clear();
        let world = World::new(
            log,
            vec![asked, second],
            |_| vec![review_ok()],
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.until_last_step(2, StepOutcome::Done).await;
        assert_eq!(world.session_issues(), ["2"]);
        wait_until(&world.driver, |s| s.run_state == RunState::Paused).await;
    }

    #[tokio::test]
    async fn a_start_the_state_refuses_does_not_hold_up_the_others() {
        // GitHub calls the first milestone something else by now.
        let mut renamed = with_approved_pr(1);
        renamed.milestone = Some("M1 renamed".to_owned());
        renamed.pull_requests[0].merge_state = MergeState::Behind;
        let config = DriverConfig {
            interval: Duration::from_millis(50),
            ..test_config()
        };
        let world = World::with_config(
            "renamed",
            vec![renamed],
            |_| vec![until_killed("s")],
            FakeWorkspace::new("C:/w"),
            config,
        )
        .await;
        world.driver.send(start("M1")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let reads = world.github.reads();
        assert!(reads < 30, "it waits between reads: {reads}");
        assert!(world.runner.calls().is_empty());
    }

    #[tokio::test]
    async fn a_dismissed_merge_refusal_is_tried_again() {
        let world = World::new(
            "merge-again",
            vec![with_approved_pr(1)],
            |_| Vec::new(),
            FakeWorkspace::new("C:/w"),
        )
        .await;
        world.github.fail_merges("405");
        world.driver.send(start("M1")).await.unwrap();
        wait_until(&world.driver, |state| !state.needs_you.is_empty()).await;
        world.github.allow_merges();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(world.github.writes().len(), 1, "once per head");
        let dismiss = Command::Dismiss {
            issue: 1,
            kind: NeedsYouKind::MergeRefused,
        };
        world.driver.send(dismiss).await.unwrap();
        eventually("the merge", || world.github.writes().len() == 2).await;
        assert!(world.reasons().is_empty());
    }

    #[test]
    fn a_needs_you_item_follows_its_issue_to_another_milestone() {
        let mut state = running_on("M1");
        apply(&mut state, queue("M2")).unwrap();
        state.running.push(running(7));
        apply(&mut state, Command::Stop { issue: Some(7) }).unwrap();
        let moved = Groups {
            not_queued: vec![issue_ref(7)],
            open: vec![7],
            ..Groups::default()
        };
        apply_read(&mut state, good_read("M2", moved, 1));
        let milestone = state.needs_you[0].issue.milestone.as_deref();
        assert_eq!(milestone, Some("M2"));
    }
}
