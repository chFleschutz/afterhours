//! The driver: it handles the owner's commands and, as the pipeline grows, runs each issue
//! through its steps (implement, review, CI, merge or hand over) as the design doc's
//! "Each issue" and "Merging" sections describe.
//!
//! While a milestone is launched, a poller task reads it from GitHub every `poll_seconds`
//! (and at once when the launched milestone changes) and the driver publishes the groups
//! GitHub decides.
//!
//! [`apply`] and [`apply_read`] are the pure state transitions and are where the rules live.
//! [`spawn`] starts the task that owns the state and the run log; everything else talks to
//! it through a [`Handle`]. The task writes the effect of every command to the run log
//! before it publishes the new state, so a restarted daemon shows the same dashboard. What
//! GitHub decides is not written: the next read brings it back.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task;

use crate::client::now_unix;
use crate::github::Github;
use crate::model::{DashboardState, NeedsYouItem, RunState};
use crate::picker::{self, Groups};
use crate::store::Store;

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
                        reason: "stopped by the owner".to_owned(),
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

/// How the driver reads GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollConfig {
    /// The owner's GitHub login.
    pub owner: String,
    /// Time between two reads of the launched milestone.
    pub interval: Duration,
}

type Request = (Command, oneshot::Sender<Result<(), CommandError>>);

/// The way to reach the driver task: send commands, read or watch its state.
#[derive(Clone)]
pub struct Handle {
    commands: mpsc::Sender<Request>,
    state: watch::Receiver<DashboardState>,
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
}

/// Loads the state from the run log and starts the driver task on it (see [`spawn`]).
pub async fn start<G: Github>(
    store: Store,
    github: Arc<G>,
    poll: PollConfig,
) -> anyhow::Result<Handle> {
    let (store, initial) = task::spawn_blocking(move || {
        let initial = store.load_state()?;
        anyhow::Ok((store, initial))
    })
    .await??;
    Ok(spawn(initial, store, github, poll))
}

/// Starts the driver task with the given state, which `store` already holds, and the poller
/// that reads the launched milestone from `github`. Both run until every [`Handle`] is
/// dropped.
pub fn spawn<G: Github>(
    initial: DashboardState,
    mut store: Store,
    github: Arc<G>,
    poll: PollConfig,
) -> Handle {
    let (commands, mut requests) = mpsc::channel::<Request>(16);
    let (reads_tx, mut reads) = mpsc::channel::<Read>(4);
    let (state_tx, state_rx) = watch::channel(initial);
    tokio::spawn(poll_loop(github, poll, state_rx.clone(), reads_tx));

    tokio::spawn(async move {
        let mut shown = Groups::default();
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some((command, reply)) = request else { break };
                    let mut next = state_tx.borrow().clone();
                    let mut result = apply(&mut next, command);
                    if result.is_ok() {
                        let to_save = drivers_own(&next, &shown);
                        let saved;
                        (store, saved) = task::spawn_blocking(move || {
                            let saved = store.save_state(&to_save);
                            (store, saved)
                        })
                        .await
                        .expect("saving to the run log panicked");
                        match saved {
                            Ok(()) => {
                                state_tx.send_replace(next);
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
            }
        }
    });
    Handle {
        commands,
        state: state_rx,
    }
}

/// Reads the launched milestone from GitHub every `poll.interval`, and at once when the
/// launched milestone changes. Ends when the driver task has ended.
async fn poll_loop<G: Github>(
    github: Arc<G>,
    poll: PollConfig,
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
            Ok(issues) => Ok(picker::groups(&issues, &milestone, &poll.owner)),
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
            () = tokio::time::sleep(poll.interval) => {}
            changed = state.wait_for(|s| s.milestone.as_deref() != Some(milestone.as_str())) => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::Relation;
    use crate::github::fake::{FakeGithub, issue};
    use crate::model::{IssueRef, RunningIssue, Step};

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

    fn spawn_with(github: FakeGithub) -> (Handle, Arc<FakeGithub>) {
        let github = Arc::new(github);
        let poll = PollConfig {
            owner: "owner".to_owned(),
            interval: Duration::from_millis(20),
        };
        (
            spawn(
                DashboardState::default(),
                Store::open_in_memory().unwrap(),
                Arc::clone(&github),
                poll,
            ),
            github,
        )
    }

    /// Starts the driver on the run log `name`, a shared in-memory database, as `serve`
    /// does at startup. Opening it again with the same name is a restart.
    async fn start_on(name: &str, github: FakeGithub) -> Handle {
        let poll = PollConfig {
            owner: "owner".to_owned(),
            interval: Duration::from_millis(20),
        };
        super::start(
            Store::open_shared_memory(name).unwrap(),
            Arc::new(github),
            poll,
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
        let poll = PollConfig {
            owner: "owner".to_owned(),
            interval: Duration::from_secs(60),
        };
        let before = spawn(initial, store, Arc::new(FakeGithub::default()), poll);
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
}
