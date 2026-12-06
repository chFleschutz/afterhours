//! The driver: it handles the owner's commands and takes the launched milestone's issues,
//! one at a time, through their steps (worktree, implement, review, CI, merge or hand over)
//! as the design doc's "Picking issues", "Each issue", "Merging" and "Safety and failures"
//! sections describe. Between issues it merges what the merge gate lets through and removes
//! the worktrees of merged PRs.
//!
//! Three tasks share the work. The driver task owns the state and the run log and applies
//! commands, reads and the worker's events. The poller reads the launched milestone from
//! GitHub every `interval` (and at once when the launched milestone changes). The worker picks
//! the next issue, runs its sessions through the [`Runner`] and reports each step; it idles
//! until the next read when nothing is ready.
//!
//! [`apply`], [`apply_read`], [`apply_event`], [`implement_outcome`], [`ci_next`] and
//! [`merge_gate`] are the pure rules. The driver task writes the effect of every command and
//! event to the run log before it publishes the new state, so a restarted daemon shows the
//! same dashboard and
//! resumes the interrupted step. What GitHub decides is not written: the next read brings it
//! back.

use std::collections::HashSet;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task;

use crate::client::now_unix;
use crate::github::{CiStatus, Github, Issue, MergeMethod, MergeState, PrState, PullRequest};
use crate::model::{DashboardState, IssueRef, NeedsYouItem, RunState, RunningIssue, Step};
use crate::picker::{self, Base, Groups};
use crate::plugin;
use crate::runner::{self, End, KillSignal, KillSwitch, RunSpec, Runner, StreamParser};
use crate::store::{self, NewStep, StepRecord, Store};
use crate::worktree::{self, Prepared, Removal, Workspace};

/// A command from the owner, sent by the dashboard or the CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Launch the pipeline on a milestone.
    Start { milestone: String },
    /// Let the current issue finish, then wait.
    Pause,
    /// Kill the running session now and put its issue in "needs you".
    Stop,
}

/// Why a command was not carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    /// The command does not fit the current state; the text says why.
    Rejected(String),
    /// The run log could not record the command's effect, so the state is unchanged.
    Storage(String),
    /// The driver task has ended, so nothing can be carried out.
    DriverGone,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(reason) => f.write_str(reason),
            Self::Storage(error) => write!(f, "the run log failed: {error}"),
            Self::DriverGone => f.write_str("the driver has stopped"),
        }
    }
}

impl std::error::Error for CommandError {}

fn rejected(reason: impl Into<String>) -> Result<(), CommandError> {
    Err(CommandError::Rejected(reason.into()))
}

/// Applies one command to the state. On rejection the state is left unchanged.
pub fn apply(state: &mut DashboardState, command: Command) -> Result<(), CommandError> {
    match command {
        Command::Start { milestone } => {
            let milestone = milestone.trim();
            if milestone.is_empty() {
                return rejected("the milestone must not be empty");
            }
            match state.run_state {
                RunState::Running | RunState::Pausing => rejected(format!(
                    "already running on milestone {}",
                    state.milestone.as_deref().unwrap_or("?")
                )),
                RunState::Idle | RunState::Paused | RunState::Stopped => {
                    if state.milestone.as_deref() != Some(milestone) {
                        // Another milestone's groups would mislead until the first read.
                        state.ready_next.clear();
                        state.waiting_for_merge.clear();
                        state.blocked.clear();
                        state.done.clear();
                        state.synced_at = None;
                        state.github_error = None;
                    }
                    state.milestone = Some(milestone.to_owned());
                    state.run_state = RunState::Running;
                    Ok(())
                }
            }
        }
        Command::Pause => match state.run_state {
            RunState::Running => {
                state.run_state = if state.running.is_some() {
                    RunState::Pausing
                } else {
                    RunState::Paused
                };
                Ok(())
            }
            other => rejected(format!("cannot pause while {other:?}")),
        },
        Command::Stop => match state.run_state {
            RunState::Running | RunState::Pausing => {
                if let Some(running) = state.running.take() {
                    state.needs_you.push(NeedsYouItem {
                        issue: running.issue,
                        reason: STOPPED_BY_OWNER.to_owned(),
                    });
                }
                state.run_state = RunState::Stopped;
                Ok(())
            }
            other => rejected(format!("cannot stop while {other:?}")),
        },
    }
}

/// One read of a milestone from GitHub: its groups, or why the read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub milestone: String,
    pub result: Result<Groups, String>,
    /// When the read finished, in Unix seconds.
    pub at: u64,
}

/// Publishes a read from GitHub. `shown` holds the groups of the last good read, so the
/// "needs you" items GitHub decided can be replaced without touching the driver's own.
///
/// A read of a milestone that is no longer launched is dropped. A failed read keeps the last
/// good groups and sets `github_error`. Returns whether the state changed.
pub fn apply_read(state: &mut DashboardState, shown: &mut Groups, read: Read) -> bool {
    if state.milestone.as_deref() != Some(read.milestone.as_str()) {
        return false;
    }
    match read.result {
        Err(error) => {
            if state.github_error.as_ref() == Some(&error) {
                return false;
            }
            state.github_error = Some(error);
        }
        Ok(groups) => {
            state
                .needs_you
                .retain(|item| !shown.needs_you.contains(item));
            state.needs_you.extend(groups.needs_you.iter().cloned());
            state.ready_next.clone_from(&groups.ready_next);
            state
                .waiting_for_merge
                .clone_from(&groups.waiting_for_merge);
            state.blocked.clone_from(&groups.blocked);
            state.done.clone_from(&groups.done);
            state.synced_at = Some(read.at);
            state.github_error = None;
            *shown = groups;
        }
    }
    true
}

/// The part of `state` the run log keeps: everything but the "needs you" items GitHub
/// decided in the last good read (`shown`), which the next read brings back.
fn drivers_own(state: &DashboardState, shown: &Groups) -> DashboardState {
    let mut own = state.clone();
    own.needs_you.retain(|item| !shown.needs_you.contains(item));
    own
}

/// How the driver works: who the owner is, how often it reads GitHub, how long a step may
/// run and where sessions find their skills and write their transcripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverConfig {
    /// The owner's GitHub login.
    pub owner: String,
    /// Time between two reads of the launched milestone, and between two looks at CI.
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
}

/// Fix-ci sessions per issue before red CI ends it in "needs you".
pub const MAX_FIX_CI: u32 = 3;
/// Failures in a row that pause the pipeline.
pub const MAX_FAILURES_IN_A_ROW: u32 = 2;
/// Update-branch rounds per issue: a PR still behind main after them goes to "needs you".
pub const MAX_UPDATES: u32 = 3;
/// Reads that may find GitHub undecided about whether a PR can merge before the gate's
/// answer (wait) stands.
const MAX_UNDECIDED_READS: u32 = 3;
/// How long the driver waits for a usage limit that reported no reset time.
const LIMIT_RETRY_SECONDS: u64 = 30 * 60;
/// The prompt that resumes a session after a usage limit reset.
pub const LIMIT_RESET_PROMPT: &str =
    "The usage limit has reset. Carry on with your task where you left off.";
/// The prompt that resumes a session after the driver or the PC died.
pub const INTERRUPTED_PROMPT: &str = "This session was interrupted: the afterhours driver \
     restarted. Check the worktree's and the PR's state, then carry on with your task where \
     you left off.";

/// "Needs you" reasons the driver gives.
pub const STOPPED_BY_OWNER: &str = "stopped by the owner";
pub const STOPPED_WITH_QUESTION: &str = "stopped with a question: answer it on the issue, \
     then remove needs-design";
pub const PAUSED_AFTER_FAILURES: &str = "two failures in a row: the pipeline paused";
/// The start of the reason for a merged PR's worktree that the driver kept.
pub const WORKTREE_KEPT: &str = "worktree kept after the merge";

/// What the worker reports to the driver task while it takes an issue through its steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A step started (or carries on after a usage limit reset).
    StepStarted {
        issue: IssueRef,
        step: Step,
        /// Unix seconds.
        at: u64,
        /// The API path of the step's transcript, when a session runs.
        transcript: Option<String>,
    },
    /// The running step waits for the usage limit to reset at `until` (Unix seconds).
    WaitingForLimit { until: u64 },
    /// The issue is finished, one way or the other.
    IssueEnded { issue: IssueRef, ending: Ending },
    /// The driver kept a merged PR's worktree, for `reason`.
    WorktreeKept { issue: IssueRef, reason: String },
    /// GitHub refused a merge the gate let through, outside the issue's own run.
    MergeRefused { issue: IssueRef, reason: String },
}

/// How an issue ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// Its PR is open, reviewed and green (or the project has no CI).
    Done,
    /// The implement session stopped with a question for the owner. Not a failure.
    Stopped,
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
        Event::StepStarted {
            issue,
            step,
            at,
            transcript,
        } => {
            // After a Stop the worker may still report a step it is about to give up.
            if matches!(state.run_state, RunState::Running | RunState::Pausing) {
                state.running = Some(RunningIssue {
                    issue,
                    step,
                    step_started_at: at,
                    transcript,
                    waiting_for_limit_until: None,
                });
            }
        }
        Event::WaitingForLimit { until } => {
            if let Some(running) = &mut state.running {
                running.waiting_for_limit_until = Some(until);
            }
        }
        Event::WorktreeKept { issue, reason } => flag_once(
            state,
            NeedsYouItem {
                issue,
                reason: format!("{WORKTREE_KEPT}: {reason}"),
            },
        ),
        Event::MergeRefused { issue, reason } => flag_once(state, NeedsYouItem { issue, reason }),
        Event::IssueEnded { issue, ending } => {
            state.running = None;
            match ending {
                Ending::Done => *failures = 0,
                Ending::Stopped => state.needs_you.push(NeedsYouItem {
                    issue,
                    reason: STOPPED_WITH_QUESTION.to_owned(),
                }),
                Ending::Killed => {
                    // Stop put the running issue in "needs you"; one killed before it showed
                    // as running gets its item here.
                    let listed = state.needs_you.iter().any(|item| {
                        item.issue.number == issue.number && item.reason == STOPPED_BY_OWNER
                    });
                    if !listed {
                        state.needs_you.push(NeedsYouItem {
                            issue,
                            reason: STOPPED_BY_OWNER.to_owned(),
                        });
                    }
                }
                Ending::Failed(reason) => {
                    state.needs_you.push(NeedsYouItem {
                        issue: issue.clone(),
                        reason,
                    });
                    *failures += 1;
                    if *failures >= MAX_FAILURES_IN_A_ROW {
                        *failures = 0;
                        if matches!(state.run_state, RunState::Running | RunState::Pausing) {
                            state.run_state = RunState::Paused;
                            state.needs_you.push(NeedsYouItem {
                                issue,
                                reason: PAUSED_AFTER_FAILURES.to_owned(),
                            });
                        }
                    }
                }
            }
            if state.run_state == RunState::Pausing {
                state.run_state = RunState::Paused;
            }
        }
    }
}

/// What the merge gate decides for an issue's PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeDecision {
    /// Every condition holds: the driver merges it.
    Merge,
    /// Every condition holds but the PR is behind its base: the driver updates the branch,
    /// and CI must pass again before the merge.
    UpdateBranch,
    /// The PR waits for the owner, for this reason.
    Wait(String),
}

/// The merge gate: the driver merges `pr` only when the issue has `auto-merge` and none of
/// the `never` labels, no one but `owner` commented on the issue, `owner` opened the PR
/// (anyone can open one that closes the issue), it is open, not a draft, targets `main`,
/// has no unresolved review thread, CI is green on its head commit, and GitHub reports it
/// mergeable. A PR GitHub reports behind `main` is updated first.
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
    if pr.ci != CiStatus::Success {
        return wait("CI is not green on the head commit".to_owned());
    }
    match pr.merge_state {
        MergeState::Clean | MergeState::HasHooks => MergeDecision::Merge,
        MergeState::Behind => MergeDecision::UpdateBranch,
        MergeState::Dirty => wait("conflicts with its base branch".to_owned()),
        MergeState::Blocked => wait("GitHub blocks the merge (branch protection)".to_owned()),
        MergeState::Unstable => wait("GitHub reports failing checks".to_owned()),
        MergeState::Draft => wait("the PR is a draft".to_owned()),
        MergeState::Unknown => wait("GitHub has not decided whether it can merge".to_owned()),
    }
}

/// Adds a "needs you" item unless the same one is listed.
fn flag_once(state: &mut DashboardState, item: NeedsYouItem) {
    if !state.needs_you.contains(&item) {
        state.needs_you.push(item);
    }
}

/// The implement step's outcome as GitHub shows it after the session: an open PR that
/// closes the issue means done; the issue unassigned with more comments than
/// `comments_before` means stopped; neither means failed.
pub fn implement_outcome(comments_before: u32, after: &Issue) -> store::Outcome {
    if after
        .pull_requests
        .iter()
        .any(|pr| pr.state == PrState::Open)
    {
        store::Outcome::Done
    } else if after.assignees.is_empty() && after.comment_count > comments_before {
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
/// [`MAX_FIX_CI`] attempts were made, then fails. `attempt` counts the CI waits of this
/// round so far, this one included.
pub fn ci_next(wait: CiWait, attempt: u32) -> CiNext {
    match wait {
        CiWait::Green | CiWait::NoChecks | CiWait::Merged => CiNext::Done,
        CiWait::Red { .. } if attempt > MAX_FIX_CI => CiNext::Fail(format!(
            "CI is still red after {MAX_FIX_CI} fix-ci attempts"
        )),
        CiWait::Red { head } => CiNext::Fix { head },
        CiWait::Closed => CiNext::Fail("the PR was closed".to_owned()),
        CiWait::Stale => CiNext::Fail("the update-branch did not move the PR's head".to_owned()),
        CiWait::Killed => CiNext::Killed,
    }
}

/// The implement prompt: the skill call, then the base the driver branched from.
pub fn implement_prompt(number: u64, branch: &str, base: Option<&Base>) -> String {
    let mut prompt = format!("/{}:implement {number} auto\n\n", plugin::NAME);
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
type KillSlot = Arc<Mutex<Option<KillSwitch>>>;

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
}

impl Handle {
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

/// What the driver loads from the run log at startup.
struct Loaded {
    state: DashboardState,
    failures: u32,
    /// The step a restart resumes.
    resume: Option<StepRecord>,
}

/// Loads the state from the run log and starts the driver on it (see [`spawn`]). A step
/// the run log shows unfinished while the pipeline was running is resumed.
pub async fn start<G: Github, R: Runner, W: Workspace>(
    store: Store,
    github: Arc<G>,
    runner: Arc<R>,
    workspace: Arc<W>,
    config: DriverConfig,
) -> anyhow::Result<Handle> {
    let (store, loaded) = task::spawn_blocking(move || {
        let state = store.load_state()?;
        let failures = store.load_run()?.consecutive_failures;
        let resume = store
            .unfinished_step()?
            .filter(|_| matches!(state.run_state, RunState::Running | RunState::Pausing));
        anyhow::Ok((
            store,
            Loaded {
                state,
                failures,
                resume,
            },
        ))
    })
    .await??;
    Ok(spawn_loaded(
        loaded, store, github, runner, workspace, config,
    ))
}

/// Starts the driver with the given state, which `store` already holds: the task that owns
/// the state, the poller that reads the launched milestone from `github`, and the worker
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
        resume: None,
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
    let handle_store = Arc::clone(&store);
    let kill: KillSlot = Arc::default();
    tokio::spawn(poll_loop(
        Arc::clone(&github),
        config.clone(),
        state_rx.clone(),
        reads_tx,
    ));
    let worker = Worker {
        github,
        runner,
        workspace,
        store: Arc::clone(&store),
        config,
        events: events_tx,
        kill: Arc::clone(&kill),
    };
    tokio::spawn(worker.work(state_rx.clone(), loaded.resume));

    let mut failures = loaded.failures;
    tokio::spawn(async move {
        let mut shown = Groups::default();
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some((command, reply)) = request else { break };
                    let stop = command == Command::Stop;
                    let mut next = state_tx.borrow().clone();
                    let mut result = apply(&mut next, command);
                    if result.is_ok() {
                        let to_save = drivers_own(&next, &shown);
                        match with_store(&store, move |store| store.save_state(&to_save)).await {
                            Ok(()) => {
                                state_tx.send_replace(next);
                                if stop && let Some(switch) = kill.lock().expect("kill lock poisoned").take() {
                                    switch.kill();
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
                    state_tx.send_if_modified(|state| apply_read(state, &mut shown, read));
                }
                Some((event, applied)) = events.recv() => {
                    let mut next = state_tx.borrow().clone();
                    let mut next_failures = failures;
                    apply_event(&mut next, &mut next_failures, event);
                    let to_save = drivers_own(&next, &shown);
                    let saved = with_store(&store, move |store| {
                        store.save_state(&to_save)?;
                        store.save_failures(next_failures)
                    })
                    .await;
                    if let Err(error) = saved {
                        // What happened, happened: show it even if the run log missed it.
                        tracing::error!("cannot write the run log: {error:#}");
                    }
                    failures = next_failures;
                    state_tx.send_replace(next);
                    let _ = applied.send(());
                }
            }
        }
    });
    Handle {
        commands,
        state: state_rx,
        store: handle_store,
    }
}

/// Reads the launched milestone from GitHub every `interval`, and at once when the launched
/// milestone changes. Ends when the driver task has ended.
async fn poll_loop<G: Github>(
    github: Arc<G>,
    config: DriverConfig,
    mut state: watch::Receiver<DashboardState>,
    reads: mpsc::Sender<Read>,
) {
    loop {
        let milestone = state.borrow_and_update().milestone.clone();
        let Some(milestone) = milestone else {
            if state.wait_for(|s| s.milestone.is_some()).await.is_err() {
                return;
            }
            continue;
        };
        let result = match github.milestone_issues(&milestone).await {
            Ok(issues) => Ok(picker::groups(
                &issues,
                &milestone,
                &config.owner,
                &config.no_auto_merge_labels,
            )),
            Err(error) => {
                tracing::warn!(%milestone, "cannot read the milestone from GitHub: {error:#}");
                Err(format!("{error:#}"))
            }
        };
        let read = Read {
            milestone: milestone.clone(),
            result,
            at: now_unix(),
        };
        if reads.send(read).await.is_err() {
            return;
        }
        tokio::select! {
            () = tokio::time::sleep(config.interval) => {}
            changed = state.wait_for(|s| s.milestone.as_deref() != Some(milestone.as_str())) => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

/// An issue the worker takes, with where its branch starts.
struct Job {
    issue: Issue,
    branch: String,
    /// `None` when a restart resumes the issue and the base is no longer known.
    base: Option<Base>,
    /// The worktree, when a restart resumes the issue.
    worktree: Option<PathBuf>,
    /// The interrupted step a restart resumes.
    resume: Option<StepRecord>,
}

/// What every step of one issue needs.
struct IssueCtx {
    milestone: String,
    number: u64,
    issue: IssueRef,
    branch: String,
    worktree: PathBuf,
    kill: KillSignal,
}

/// How a session starts.
enum Start {
    Fresh(String),
    Resume { session_id: String, prompt: String },
}

/// What the between-issues pass remembers from one read to the next.
#[derive(Default)]
struct Tidy {
    /// Branches of merged PRs whose worktree was kept, so each is reported once.
    kept: HashSet<String>,
    /// `(PR, head)` of merges GitHub refused.
    failed_merges: HashSet<(u64, String)>,
}

/// The task that picks issues and takes each through its steps, one at a time.
struct Worker<G, R, W> {
    github: Arc<G>,
    runner: Arc<R>,
    workspace: Arc<W>,
    store: SharedStore,
    config: DriverConfig,
    events: mpsc::Sender<Report>,
    /// Where the driver task finds the running issue's kill switch for Stop.
    kill: KillSlot,
}

impl<G: Github, R: Runner, W: Workspace> Worker<G, R, W> {
    /// While the pipeline runs: pick the next issue (or resume the interrupted one), take it
    /// through its steps, report how it ended; idle until GitHub changes when nothing is
    /// ready. Ends when the driver task has ended.
    async fn work(
        self,
        mut state: watch::Receiver<DashboardState>,
        mut resume: Option<StepRecord>,
    ) {
        let mut tidy = Tidy::default();
        loop {
            let resuming = resume.is_some();
            let milestone = match state
                .wait_for(|s| {
                    s.run_state == RunState::Running
                        || (resuming && s.run_state == RunState::Pausing)
                })
                .await
            {
                Ok(current) => current.milestone.clone(),
                Err(_) => return,
            };
            let Some(milestone) = milestone else {
                if !idle(&mut state).await {
                    return;
                }
                continue;
            };
            let switch = KillSwitch::default();
            *self.kill.lock().expect("kill lock poisoned") = Some(switch.clone());
            let issues = match self.github.milestone_issues(&milestone).await {
                Ok(issues) => issues,
                Err(error) => {
                    tracing::warn!(%milestone, "cannot read the milestone: {error:#}");
                    if !idle(&mut state).await {
                        return;
                    }
                    continue;
                }
            };
            let job = match resume.take() {
                Some(step) => match self.resume_job(step, &issues).await {
                    Some(job) => job,
                    None => continue,
                },
                None => {
                    if self.between_issues(&issues, &mut tidy).await {
                        // A merge changed the milestone: read it again before the pick.
                        continue;
                    }
                    let Some(pick) = picker::next(&issues, &milestone, &self.config.owner) else {
                        if !idle(&mut state).await {
                            return;
                        }
                        continue;
                    };
                    // Show the issue as running before any work on it, so a Pause from
                    // now on lets it finish. A state that drops the step was paused or
                    // stopped while GitHub was read: skip the pick.
                    let number = pick.issue.number;
                    let setup_log = format!("/api/transcripts/{number}/setup.log");
                    self.started(&issue_ref(pick.issue), Step::Implement, Some(setup_log))
                        .await;
                    if state
                        .borrow()
                        .running
                        .as_ref()
                        .is_none_or(|running| running.issue.number != number)
                    {
                        continue;
                    }
                    Job {
                        branch: worktree::branch_name(pick.issue),
                        issue: pick.issue.clone(),
                        base: Some(pick.base),
                        worktree: None,
                        resume: None,
                    }
                }
            };
            let issue = issue_ref(&job.issue);
            let ending = self.run_issue(&milestone, job, switch.signal()).await;
            self.kill.lock().expect("kill lock poisoned").take();
            // The next pick waits until the state shows how this issue ended (a pause).
            if !self.publish(Event::IssueEnded { issue, ending }).await {
                return;
            }
        }
    }

    /// The job that resumes an interrupted step, or `None` (with the step ended as failed)
    /// when its issue is no longer open in the milestone or its worktree is unknown.
    async fn resume_job(&self, step: StepRecord, issues: &[Issue]) -> Option<Job> {
        let issue = issues
            .iter()
            .find(|issue| issue.number == step.issue && issue.open);
        let (Some(issue), Some(worktree)) = (issue, step.worktree.clone()) else {
            tracing::warn!(issue = step.issue, "cannot resume the interrupted step");
            self.end_row(step.id, store::Outcome::Failed).await;
            return None;
        };
        Some(Job {
            branch: step
                .branch
                .clone()
                .unwrap_or_else(|| worktree::branch_name(issue)),
            issue: issue.clone(),
            base: None,
            worktree: Some(worktree),
            resume: Some(step),
        })
    }

    /// Takes one issue through its worktree, implement, review and CI.
    async fn run_issue(&self, milestone: &str, job: Job, kill: KillSignal) -> Ending {
        let number = job.issue.number;
        let issue = issue_ref(&job.issue);
        let worktree = match job.worktree {
            Some(worktree) => worktree,
            None => {
                let base = job.base.as_ref().map_or(picker::MAIN, Base::branch);
                let prepared = self
                    .workspace
                    .prepare(number, &job.branch, &format!("origin/{base}"), kill.clone())
                    .await;
                match prepared {
                    Ok(Prepared::Ready(worktree)) => worktree,
                    Ok(Prepared::Killed) => return Ending::Killed,
                    Err(error) => {
                        return Ending::Failed(format!("cannot create the worktree: {error:#}"));
                    }
                }
            }
        };
        let ctx = IssueCtx {
            milestone: milestone.to_owned(),
            number,
            issue,
            branch: job.branch,
            worktree,
            kill,
        };
        let mut resume = job.resume;
        let resumed_step = resume.as_ref().map(|step| step.step);

        if resumed_step.is_none() || resumed_step == Some(Step::Implement) {
            let start = match resume.take() {
                Some(step) => self
                    .resume_start(&step, || {
                        implement_prompt(number, &ctx.branch, job.base.as_ref())
                    })
                    .map(|start| (step.id, start)),
                None => None,
            };
            if let Err(ending) = self
                .implement(&ctx, job.issue.comment_count, job.base.as_ref(), start)
                .await
            {
                return ending;
            }
        }
        let pr = match self.open_pr(&ctx).await {
            Ok(pr) => pr,
            Err(ending) => return ending,
        };
        if resumed_step != Some(Step::Ci) {
            let start = match resume.take() {
                Some(step) => self
                    .resume_start(&step, || review_prompt(pr))
                    .map(|start| (step.id, start)),
                None => None,
            };
            if let Err(ending) = self.review(&ctx, pr, start).await {
                return ending;
            }
        }
        let (ending, attempt) = self.ci(&ctx, pr, resume.take(), 1, None).await;
        if ending != Ending::Done {
            return ending;
        }
        self.merge_or_hand_over(&ctx, pr, attempt).await
    }

    /// Between issues: merges every PR of the milestone the gate lets through (an
    /// interrupted merge step, or `auto-merge` added after the hand-over), and removes the
    /// worktree and local branch of every merged PR, whoever merged it. A worktree it must
    /// keep goes to "needs you", once per branch; a merge GitHub refused is not tried again
    /// at the same head. Returns whether it merged a PR.
    async fn between_issues(&self, issues: &[Issue], tidy: &mut Tidy) -> bool {
        let mut merged_any = false;
        for issue in issues {
            for pr in &issue.pull_requests {
                match pr.state {
                    PrState::Open if issue.open => {
                        let decision = merge_gate(
                            issue,
                            pr,
                            &self.config.owner,
                            &self.config.no_auto_merge_labels,
                        );
                        let attempt = (pr.number, pr.head_commit.clone());
                        if decision == MergeDecision::Merge
                            && !tidy.failed_merges.contains(&attempt)
                        {
                            match self.merge(issue.number, pr).await {
                                Ok(()) => merged_any = true,
                                Err(error) => {
                                    tidy.failed_merges.insert(attempt);
                                    self.publish(Event::MergeRefused {
                                        issue: issue_ref(issue),
                                        reason: format!(
                                            "cannot merge PR #{}: {error:#}",
                                            pr.number
                                        ),
                                    })
                                    .await;
                                }
                            }
                        }
                    }
                    PrState::Merged if !tidy.kept.contains(&pr.head_branch) => {
                        match self
                            .workspace
                            .remove(&pr.head_branch, &pr.head_commit)
                            .await
                        {
                            Ok(Removal::Removed) => tracing::info!(
                                issue = issue.number,
                                branch = %pr.head_branch,
                                "removed the merged PR's worktree"
                            ),
                            Ok(Removal::Absent) => {}
                            Ok(Removal::Refused(reason)) => {
                                tidy.kept.insert(pr.head_branch.clone());
                                self.publish(Event::WorktreeKept {
                                    issue: issue_ref(issue),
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
                    _ => {}
                }
            }
        }
        merged_any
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
    /// leaves it to the owner, whose "waiting for your merge" group shows it. `attempt` is
    /// the last CI step's.
    async fn merge_or_hand_over(&self, ctx: &IssueCtx, pr: u64, mut attempt: u32) -> Ending {
        let mut updates = 0;
        let mut undecided = 0;
        let mut kill = ctx.kill.clone();
        loop {
            if kill.is_requested() {
                return Ending::Killed;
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
            if found.merge_state == MergeState::Unknown && undecided < MAX_UNDECIDED_READS {
                undecided += 1;
                tokio::select! {
                    () = tokio::time::sleep(self.config.interval) => {}
                    () = kill.requested() => return Ending::Killed,
                }
                continue;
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
                MergeDecision::Merge => {
                    return match self.merge(ctx.number, found).await {
                        Ok(()) => Ending::Done,
                        Err(error) => Ending::Failed(format!("cannot merge PR #{pr}: {error:#}")),
                    };
                }
                MergeDecision::UpdateBranch => {
                    if updates >= MAX_UPDATES {
                        return Ending::Failed(format!(
                            "PR #{pr} fell behind main {MAX_UPDATES} times while CI ran: \
                             merge it yourself"
                        ));
                    }
                    let old_head = found.head_commit.clone();
                    if let Err(error) = self.github.update_branch(pr, &old_head).await {
                        return Ending::Failed(format!(
                            "cannot update PR #{pr} with main: {error:#}"
                        ));
                    }
                    tracing::info!(issue = ctx.number, pr, "updated with main");
                    updates += 1;
                    undecided = 0;
                    let (ending, last) = self.ci(ctx, pr, None, attempt + 1, Some(old_head)).await;
                    if ending != Ending::Done {
                        return ending;
                    }
                    attempt = last;
                }
            }
        }
    }

    /// How an interrupted step's session starts again: resumed when its id is known (from
    /// the run log, else from its transcript), else afresh with `fresh`'s prompt.
    fn resume_start(&self, step: &StepRecord, fresh: impl FnOnce() -> String) -> Option<Start> {
        Some(match self.session_id_of(step) {
            Some(session_id) => Start::Resume {
                session_id,
                prompt: INTERRUPTED_PROMPT.to_owned(),
            },
            None => Start::Fresh(fresh()),
        })
    }

    /// An interrupted step's session id: from the run log, else from its transcript.
    fn session_id_of(&self, step: &StepRecord) -> Option<String> {
        step.session_id.clone().or_else(|| {
            let transcript = runner::transcript_path(
                &self.config.data_dir,
                step.issue,
                step_slug(step.step),
                step.attempt,
            );
            session_id_in(&transcript)
        })
    }

    /// Implement: a fresh session runs the implement skill (or the interrupted one resumes),
    /// then GitHub says how it went.
    async fn implement(
        &self,
        ctx: &IssueCtx,
        comments_before: u32,
        base: Option<&Base>,
        resumed: Option<(i64, Start)>,
    ) -> Result<(), Ending> {
        let (row, start) = match resumed {
            Some(resumed) => resumed,
            None => (
                self.open_row(ctx, Step::Implement, 1).await?,
                Start::Fresh(implement_prompt(ctx.number, &ctx.branch, base)),
            ),
        };
        let outcome = self.session(ctx, Step::Implement, row, 1, start).await?;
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
        self.end_row(row, outcome).await;
        match outcome {
            store::Outcome::Done => Ok(()),
            store::Outcome::Stopped => {
                if !after.has_label(picker::NEEDS_DESIGN)
                    && let Err(error) = self
                        .github
                        .add_label(ctx.number, picker::NEEDS_DESIGN)
                        .await
                {
                    tracing::warn!(issue = ctx.number, "cannot add needs-design: {error:#}");
                }
                Err(Ending::Stopped)
            }
            store::Outcome::Failed | store::Outcome::Killed => {
                Err(Ending::Failed(error.unwrap_or_else(|| {
                    "the implement session ended without a PR or a question".to_owned()
                })))
            }
        }
    }

    /// Review: a fresh session runs the review skill on the PR.
    async fn review(
        &self,
        ctx: &IssueCtx,
        pr: u64,
        resumed: Option<(i64, Start)>,
    ) -> Result<(), Ending> {
        let (row, start) = match resumed {
            Some(resumed) => resumed,
            None => (
                self.open_row(ctx, Step::Review, 1).await?,
                Start::Fresh(review_prompt(pr)),
            ),
        };
        let outcome = self.session(ctx, Step::Review, row, 1, start).await?;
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
    /// [`MAX_FIX_CI`] times. Each wait (with its fix-ci session) is one `ci` step, numbered
    /// from `first_attempt`. `old_head`, after an update-branch, is the head before it: the
    /// first wait looks only at a newer one. Returns the ending and the last step's attempt.
    async fn ci(
        &self,
        ctx: &IssueCtx,
        pr: u64,
        mut resumed: Option<StepRecord>,
        first_attempt: u32,
        mut old_head: Option<String>,
    ) -> (Ending, u32) {
        // A resumed step keeps counting from the round's first attempt, so a restart gives
        // no new fix-ci sessions.
        let first = first_attempt;
        let mut attempt = first_attempt;
        loop {
            let (row, interrupted_fix) = match resumed.take() {
                Some(step) => {
                    attempt = step.attempt;
                    // A fix-ci session ran when the step has a session id, in the run log
                    // or its transcript; otherwise the driver was waiting for CI.
                    let start = self.session_id_of(&step).map(|session_id| Start::Resume {
                        session_id,
                        prompt: INTERRUPTED_PROMPT.to_owned(),
                    });
                    (step.id, start)
                }
                None => match self.open_row(ctx, Step::Ci, attempt).await {
                    Ok(row) => (row, None),
                    Err(ending) => return (ending, attempt),
                },
            };
            if let Some(start) = interrupted_fix {
                if let Err(ending) = self.fix_ci(ctx, row, attempt, start, None).await {
                    return (ending, attempt);
                }
                attempt += 1;
                continue;
            }
            self.started(&ctx.issue, Step::Ci, None).await;
            let wait = self.wait_for_ci(ctx, pr, old_head.take().as_deref()).await;
            match ci_next(wait, attempt - first + 1) {
                CiNext::Done => {
                    self.end_row(row, store::Outcome::Done).await;
                    return (Ending::Done, attempt);
                }
                CiNext::Fail(reason) => {
                    self.end_row(row, store::Outcome::Failed).await;
                    return (Ending::Failed(reason), attempt);
                }
                CiNext::Killed => {
                    self.end_row(row, store::Outcome::Killed).await;
                    return (Ending::Killed, attempt);
                }
                CiNext::Fix { head } => {
                    let start = Start::Fresh(fix_ci_prompt(pr));
                    if let Err(ending) = self.fix_ci(ctx, row, attempt, start, Some(&head)).await {
                        return (ending, attempt);
                    }
                    attempt += 1;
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

    /// The number of the issue's open PR, read from GitHub.
    async fn open_pr(&self, ctx: &IssueCtx) -> Result<u64, Ending> {
        let issue = self.read_issue(ctx).await.map_err(|error| {
            Ending::Failed(format!(
                "cannot read #{} from GitHub: {error:#}",
                ctx.number
            ))
        })?;
        open_pr(&issue)
            .map(|pr| pr.number)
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
        let spec = |prompt: String| RunSpec {
            cwd: ctx.worktree.clone(),
            prompt,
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
        let (mut result, fresh_prompt) = match start {
            Start::Fresh(prompt) => (self.runner.run(spec(prompt.clone())).await, prompt),
            Start::Resume { session_id, prompt } => {
                self.record_session(row, &session_id).await;
                let fresh = prompt.clone();
                (self.runner.resume(&session_id, spec(prompt)).await, fresh)
            }
        };
        loop {
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.end_row(row, store::Outcome::Failed).await;
                    return Err(Ending::Failed(format!("cannot run claude: {error:#}")));
                }
            };
            if let Some(session_id) = &outcome.session_id {
                self.record_session(row, session_id).await;
            }
            let End::UsageLimit { resets_at } = outcome.end else {
                return Ok(outcome);
            };
            let now = now_unix();
            let until = resets_at.unwrap_or(now + LIMIT_RETRY_SECONDS).max(now);
            self.publish(Event::WaitingForLimit { until }).await;
            let mut kill = ctx.kill.clone();
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(until - now)) => {}
                () = kill.requested() => {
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
            result = match outcome.session_id {
                Some(session_id) => {
                    self.runner
                        .resume(&session_id, spec(LIMIT_RESET_PROMPT.to_owned()))
                        .await
                }
                None => self.runner.run(spec(fresh_prompt.clone())).await,
            };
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

    /// Records a step as it starts; `Err` ends the issue when the run log fails.
    async fn open_row(&self, ctx: &IssueCtx, step: Step, attempt: u32) -> Result<i64, Ending> {
        let new = NewStep {
            issue: ctx.number,
            step,
            attempt,
            session_id: None,
            worktree: Some(ctx.worktree.clone()),
            branch: Some(ctx.branch.clone()),
            started_at: now_unix(),
        };
        with_store(&self.store, move |store| store.start_step(&new))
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
                Err(_) => {
                    tries += 1;
                    tokio::time::sleep(self.config.interval).await;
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

/// Waits until GitHub was read again or the run state changed. `false` when the driver
/// task has ended.
async fn idle(state: &mut watch::Receiver<DashboardState>) -> bool {
    let (synced_at, run_state) = {
        let current = state.borrow_and_update();
        (current.synced_at, current.run_state)
    };
    state
        .wait_for(|s| s.synced_at != synced_at || s.run_state != run_state)
        .await
        .is_ok()
}

fn review_prompt(pr: u64) -> String {
    format!("/{}:review {pr}", plugin::NAME)
}

fn fix_ci_prompt(pr: u64) -> String {
    format!("/{}:fix-ci {pr}", plugin::NAME)
}

fn open_pr(issue: &Issue) -> Option<&PullRequest> {
    issue
        .pull_requests
        .iter()
        .find(|pr| pr.state == PrState::Open)
}

fn issue_ref(issue: &Issue) -> IssueRef {
    IssueRef::new(issue.number, issue.title.clone(), issue.url.clone())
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
    use crate::github::fake::{FakeGithub, Write, green_pr, issue};
    use crate::github::{MergeState, Relation};
    use crate::runner::fake::{FakeRunner, Script};
    use crate::store::{Outcome as StepOutcome, StepRecord};
    use crate::worktree::fake::FakeWorkspace;

    fn start(milestone: &str) -> Command {
        Command::Start {
            milestone: milestone.to_owned(),
        }
    }

    fn running_on(milestone: &str) -> DashboardState {
        let mut state = DashboardState::default();
        apply(&mut state, start(milestone)).unwrap();
        state
    }

    fn with_running_issue(mut state: DashboardState) -> DashboardState {
        state.running = Some(RunningIssue {
            issue: IssueRef::new(7, "Add the picker", "https://github.com/o/r/issues/7"),
            step: Step::Implement,
            step_started_at: 0,
            transcript: None,
            waiting_for_limit_until: None,
        });
        state
    }

    #[test]
    fn start_from_idle_runs_on_the_milestone() {
        let state = running_on(" M1 ");
        assert_eq!(state.run_state, RunState::Running);
        assert_eq!(state.milestone.as_deref(), Some("M1"));
    }

    #[test]
    fn start_rejects_an_empty_milestone() {
        let mut state = DashboardState::default();
        assert!(apply(&mut state, start("  ")).is_err());
        assert_eq!(state, DashboardState::default());
    }

    #[test]
    fn start_while_running_is_rejected_and_keeps_the_milestone() {
        let mut state = running_on("M1");
        assert!(apply(&mut state, start("M2")).is_err());
        assert_eq!(state.milestone.as_deref(), Some("M1"));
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
        assert!(state.running.is_some());
    }

    #[test]
    fn pause_while_idle_is_rejected() {
        let mut state = DashboardState::default();
        assert!(apply(&mut state, Command::Pause).is_err());
    }

    #[test]
    fn stop_moves_the_running_issue_to_needs_you() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, Command::Stop).unwrap();
        assert_eq!(state.run_state, RunState::Stopped);
        assert!(state.running.is_none());
        assert_eq!(state.needs_you.len(), 1);
        assert_eq!(state.needs_you[0].issue.number, 7);
    }

    #[test]
    fn start_after_stop_runs_again() {
        let mut state = running_on("M1");
        apply(&mut state, Command::Stop).unwrap();
        apply(&mut state, start("M1")).unwrap();
        assert_eq!(state.run_state, RunState::Running);
    }

    fn issue_ref(number: u64) -> IssueRef {
        IssueRef::new(
            number,
            "t",
            format!("https://github.com/o/r/issues/{number}"),
        )
    }

    fn flag(number: u64, login: &str) -> NeedsYouItem {
        NeedsYouItem {
            issue: issue_ref(number),
            reason: format!("comment from {login}"),
        }
    }

    fn good_read(milestone: &str, groups: Groups, at: u64) -> Read {
        Read {
            milestone: milestone.to_owned(),
            result: Ok(groups),
            at,
        }
    }

    #[test]
    fn a_read_publishes_the_groups() {
        let mut state = running_on("M1");
        let mut shown = Groups::default();
        let groups = Groups {
            ready_next: vec![issue_ref(1)],
            waiting_for_merge: vec![issue_ref(2)],
            blocked: vec![issue_ref(3)],
            done: vec![issue_ref(4)],
            needs_you: vec![flag(1, "alice")],
        };
        assert!(apply_read(
            &mut state,
            &mut shown,
            good_read("M1", groups.clone(), 50)
        ));
        assert_eq!(state.ready_next, groups.ready_next);
        assert_eq!(state.waiting_for_merge, groups.waiting_for_merge);
        assert_eq!(state.blocked, groups.blocked);
        assert_eq!(state.done, groups.done);
        assert_eq!(state.needs_you, groups.needs_you);
        assert_eq!(state.synced_at, Some(50));
        assert_eq!(shown, groups);
    }

    #[test]
    fn a_read_replaces_githubs_flags_and_keeps_the_drivers_own() {
        let mut state = with_running_issue(running_on("M1"));
        let mut shown = Groups::default();
        let first = Groups {
            needs_you: vec![flag(1, "alice")],
            ..Groups::default()
        };
        apply_read(&mut state, &mut shown, good_read("M1", first, 1));
        apply(&mut state, Command::Stop).unwrap();
        assert_eq!(state.needs_you.len(), 2);

        let second = Groups {
            needs_you: vec![flag(2, "bob")],
            ..Groups::default()
        };
        apply_read(&mut state, &mut shown, good_read("M1", second, 2));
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
        assert!(!apply_read(
            &mut state,
            &mut Groups::default(),
            good_read("M1", groups, 1)
        ));
        assert_eq!(state, before);
    }

    #[test]
    fn a_failed_read_keeps_the_last_groups_until_a_good_one() {
        let mut state = running_on("M1");
        let mut shown = Groups::default();
        let groups = Groups {
            ready_next: vec![issue_ref(1)],
            ..Groups::default()
        };
        apply_read(&mut state, &mut shown, good_read("M1", groups.clone(), 1));

        let failed = Read {
            milestone: "M1".to_owned(),
            result: Err("GitHub answered 502".to_owned()),
            at: 2,
        };
        assert!(apply_read(&mut state, &mut shown, failed.clone()));
        assert_eq!(state.github_error.as_deref(), Some("GitHub answered 502"));
        assert_eq!(state.ready_next, groups.ready_next);
        assert_eq!(state.synced_at, Some(1));
        assert!(
            !apply_read(&mut state, &mut shown, failed),
            "the same error again changes nothing"
        );

        apply_read(&mut state, &mut shown, good_read("M1", groups, 3));
        assert_eq!(state.github_error, None);
        assert_eq!(state.synced_at, Some(3));
    }

    #[test]
    fn start_on_another_milestone_clears_the_groups() {
        let mut state = running_on("M1");
        apply_read(
            &mut state,
            &mut Groups::default(),
            good_read(
                "M1",
                Groups {
                    ready_next: vec![issue_ref(1)],
                    ..Groups::default()
                },
                1,
            ),
        );
        apply(&mut state, Command::Pause).unwrap();
        let mut same = state.clone();
        apply(&mut same, start("M1")).unwrap();
        assert_eq!(
            same.ready_next.len(),
            1,
            "the same milestone keeps its groups"
        );

        apply(&mut state, start("M2")).unwrap();
        assert!(state.ready_next.is_empty());
        assert_eq!(state.synced_at, None);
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
        let (driver, github) = spawn_with(FakeGithub::with("M1", vec![issue(1, "owner"), blocked]));
        assert_eq!(
            driver.state().synced_at,
            None,
            "nothing is read before Start"
        );

        driver.send(start("M1")).await.unwrap();
        wait_until(&driver, |state| state.synced_at.is_some()).await;
        let state = driver.state();
        assert_eq!(state.ready_next[0].number, 1);
        assert_eq!(state.blocked[0].number, 2);

        let mut closed = issue(1, "owner");
        closed.open = false;
        github.set("M1", vec![closed, issue(2, "owner")]);
        wait_until(&driver, |state| state.done.len() == 1).await;
        assert_eq!(driver.state().ready_next[0].number, 2);
    }

    #[tokio::test]
    async fn a_failed_read_shows_on_the_dashboard() {
        let (driver, _github) = spawn_with(FakeGithub::default());
        driver.send(start("nope")).await.unwrap();
        wait_until(&driver, |state| state.github_error.is_some()).await;
        assert!(driver.state().github_error.unwrap().contains("nope"));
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
        assert_eq!(after.state().milestone.as_deref(), Some("v0.1"));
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
        before.send(Command::Stop).await.unwrap();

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
        apply_event(&mut state, &mut failures, ended(1, Ending::Stopped));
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
        assert!(state.running.is_none());
    }

    #[test]
    fn a_killed_issue_is_in_needs_you_once() {
        let mut state = with_running_issue(running_on("M1"));
        apply(&mut state, Command::Stop).unwrap();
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
        apply(&mut state, Command::Stop).unwrap();
        let started = Event::StepStarted {
            issue: issue_ref(1),
            step: Step::Review,
            at: 5,
            transcript: None,
        };
        apply_event(&mut state, &mut 0, started.clone());
        assert!(state.running.is_none());

        let mut state = running_on("M1");
        apply_event(&mut state, &mut 0, started);
        apply_event(&mut state, &mut 0, Event::WaitingForLimit { until: 99 });
        let running = state.running.unwrap();
        assert_eq!((running.step, running.step_started_at), (Step::Review, 5));
        assert_eq!(running.waiting_for_limit_until, Some(99));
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
            (MergeState::Dirty, "conflicts"),
            (MergeState::Blocked, "blocks the merge"),
            (MergeState::Unstable, "failing checks"),
            (MergeState::Draft, "draft"),
            (MergeState::Unknown, "has not decided"),
        ] {
            let (issue, mut pr) = approved();
            pr.merge_state = state;
            waits(gate(&issue, &pr), why);
        }
    }

    #[test]
    fn the_gate_updates_a_pr_behind_main_first() {
        let (issue, mut pr) = approved();
        pr.merge_state = MergeState::Behind;
        assert_eq!(gate(&issue, &pr), MergeDecision::UpdateBranch);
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
        let main = implement_prompt(5, "feat/x", Some(&Base::Main));
        assert!(main.starts_with("/afterhours:implement 5 auto\n"));
        assert!(main.contains("branch `feat/x` from `origin/main`. Open the PR against `main`."));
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
            let github = Arc::new(FakeGithub::with("M1", issues));
            let runner = Arc::new(FakeRunner::scripted(script(&github)));
            let workspace = Arc::new(workspace);
            let driver = super::start(
                Store::open_shared_memory(log).unwrap(),
                Arc::clone(&github),
                Arc::clone(&runner),
                Arc::clone(&workspace),
                test_config(),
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
            wait_until(&self.driver, |state| state.running.is_none()).await;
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
            state.running.as_ref().is_some_and(|r| r.step == Step::Ci)
        })
        .await;
        let running = world.driver.state().running.unwrap();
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
                .as_ref()
                .and_then(|r| r.transcript.as_deref())
                .is_some_and(|t| t.ends_with("implement-1.jsonl"))
        })
        .await;
        world.driver.send(Command::Stop).await.unwrap();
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
            state.running.as_ref().is_some_and(|r| r.step == Step::Ci)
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
        wait_until(&world.driver, |state| state.synced_at.is_some()).await;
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
                        resets_at: Some(now_unix() + 1),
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
                .as_ref()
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
            store
                .start_step(&NewStep {
                    issue: 1,
                    step: Step::Implement,
                    attempt: 1,
                    session_id: Some("s-old".to_owned()),
                    worktree: Some(PathBuf::from("C:/w/my issue")),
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
            assert_eq!(calls[0].cwd, Path::new("C:/w/my issue"));
            assert!(world.workspace.calls().is_empty(), "the worktree is kept");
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
        // Three fix-ci sessions ran; the driver died waiting for CI after the third.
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
            store.steps_for_issue(1).unwrap()[0].outcome == Some(StepOutcome::Failed)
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
        apply(&mut stopped, Command::Stop).unwrap();
        store.save_state(&stopped).unwrap();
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
        wait_until(&world.driver, |state| state.done.len() == 1).await;
        assert!(world.driver.state().waiting_for_merge.is_empty());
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
        wait_until(&world.driver, |state| state.waiting_for_merge.len() == 1).await;
        let waiting = &world.driver.state().waiting_for_merge[0];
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
        wait_until(&world.driver, |state| state.waiting_for_merge.len() == 1).await;
        assert_eq!(
            world.driver.state().waiting_for_merge[0].note.as_deref(),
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
            ["worktree kept after the merge: the worktree has uncommitted changes"]
        );
        assert!(world.workspace.has_worktree("feat/one"));
        assert!(world.workspace.removed().is_empty());
        assert_eq!(world.failures(), 0);
    }
}
