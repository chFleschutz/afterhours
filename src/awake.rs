//! Keeps the PC awake while an issue runs: Windows would otherwise sleep in the middle of an
//! unattended session, because it counts only the owner's input as use. Between issues, and
//! while the pipeline waits for the owner, the PC may sleep. The screen may turn off always.

use tokio::sync::watch;

use crate::model::DashboardState;

/// Whether the PC must stay awake in this state: an issue runs, or a session answers the owner.
pub fn needed(state: &DashboardState) -> bool {
    !state.running.is_empty() || state.talks.iter().any(|talk| !talk.terminal)
}

/// Follows the driver's state until the driver is gone.
pub fn spawn(mut state: watch::Receiver<DashboardState>) {
    // Windows ties the request to the thread that makes it, so one thread makes them all.
    let (wanted, requests) = std::sync::mpsc::channel::<bool>();
    let thread = std::thread::Builder::new().name("keep-awake".to_owned());
    if let Err(error) = thread.spawn(move || requests.into_iter().for_each(keep_awake)) {
        tracing::warn!("cannot keep the PC awake while an issue runs: {error}");
        return;
    }
    tokio::spawn(async move {
        let mut last = false;
        loop {
            let now = needed(&state.borrow_and_update());
            if now != last && wanted.send(now).is_err() {
                return;
            }
            last = now;
            if state.changed().await.is_err() {
                return;
            }
        }
    });
}

#[cfg(windows)]
fn keep_awake(on: bool) {
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    let flags = if on {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    // SAFETY: a plain call without pointers.
    if unsafe { SetThreadExecutionState(flags) } == 0 {
        tracing::warn!(
            "Windows refused to {} awake",
            if on { "stay" } else { "stop staying" }
        );
    }
}

#[cfg(not(windows))]
fn keep_awake(_on: bool) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{IssueRef, RunState, RunningIssue, Step, Talk};

    #[test]
    fn only_a_running_issue_keeps_the_pc_awake() {
        let mut state = DashboardState {
            run_state: RunState::Running,
            ..DashboardState::default()
        };
        assert!(!needed(&state), "waiting for GitHub to change");
        state.running.push(RunningIssue {
            issue: IssueRef::new(1, "t", "u"),
            step: Step::Ci,
            step_started_at: 0,
            transcript: None,
            waiting_for_limit_until: None,
        });
        assert!(needed(&state));

        state.running.clear();
        state.talks.push(Talk {
            issue: 1,
            transcript: String::new(),
            since: 0,
            terminal: false,
        });
        assert!(needed(&state), "it answers the owner");
        state.talks[0].terminal = true;
        assert!(!needed(&state), "the owner sits at the PC");
    }
}
