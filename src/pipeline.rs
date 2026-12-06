//! The driver: it handles the owner's commands and, as the pipeline grows, runs each issue
//! through its steps (implement, review, CI, merge or hand over) as the design doc's
//! "Each issue" and "Merging" sections describe.
//!
//! [`apply`] is the pure state transition and is where the rules live. [`spawn`] starts the
//! task that owns the state; everything else talks to it through a [`Handle`].

use std::fmt;

use tokio::sync::{mpsc, oneshot, watch};

use crate::model::{DashboardState, NeedsYouItem, RunState};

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
    /// The driver task has ended, so nothing can be carried out.
    DriverGone,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(reason) => f.write_str(reason),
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

/// Starts the driver task with the given state. It runs until every [`Handle`] is dropped.
pub fn spawn(initial: DashboardState) -> Handle {
    let (commands, mut requests) = mpsc::channel::<Request>(16);
    let (state_tx, state_rx) = watch::channel(initial);
    tokio::spawn(async move {
        while let Some((command, reply)) = requests.recv().await {
            let mut result = Ok(());
            state_tx.send_if_modified(|state| {
                result = apply(state, command);
                result.is_ok()
            });
            // The sender may have gone away; the command was still applied.
            let _ = reply.send(result);
        }
    });
    Handle {
        commands,
        state: state_rx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            issue: IssueRef {
                number: 7,
                title: "Add the picker".to_owned(),
                url: "https://github.com/o/r/issues/7".to_owned(),
            },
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

    #[tokio::test]
    async fn handle_applies_commands_and_publishes_the_state() {
        let driver = spawn(DashboardState::default());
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
}
