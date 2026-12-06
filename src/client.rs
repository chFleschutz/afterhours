//! The CLI side: calls the daemon's localhost API and renders the terminal status view.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};

use crate::model::{DashboardState, IssueRef, RunState, StartRequest, Step};

/// A client of the daemon's API.
pub struct Client {
    base: String,
    http: reqwest::Client,
}

impl Client {
    pub fn new(base: String) -> Self {
        Self {
            base,
            http: reqwest::Client::new(),
        }
    }

    pub async fn state(&self) -> anyhow::Result<DashboardState> {
        let response = self
            .http
            .get(self.url("/api/state"))
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Ok(response.error_for_status()?.json().await?)
    }

    pub async fn start(&self, milestone: &str) -> anyhow::Result<()> {
        let body = StartRequest {
            milestone: milestone.to_owned(),
        };
        self.finish(self.http.post(self.url("/api/start")).json(&body))
            .await
    }

    pub async fn pause(&self) -> anyhow::Result<()> {
        self.finish(self.http.post(self.url("/api/pause"))).await
    }

    pub async fn stop(&self) -> anyhow::Result<()> {
        self.finish(self.http.post(self.url("/api/stop"))).await
    }

    async fn finish(&self, request: reqwest::RequestBuilder) -> anyhow::Result<()> {
        let response = request.send().await.with_context(|| self.unreachable())?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let reason = response.text().await.unwrap_or_default();
        bail!("the daemon refused ({status}): {reason}")
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn unreachable(&self) -> String {
        format!(
            "cannot reach the daemon at {}; is `afterhours serve` running?",
            self.base
        )
    }
}

/// The current time in Unix seconds.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Renders the dashboard groups as plain text, in the dashboard's order.
pub fn render_status(state: &DashboardState, now: u64) -> String {
    let mut out = String::new();
    let run_state = match state.run_state {
        RunState::Idle => "idle",
        RunState::Running => "running",
        RunState::Pausing => "pausing after the current issue",
        RunState::Paused => "paused",
        RunState::Stopped => "stopped",
    };
    let milestone = state.milestone.as_deref().unwrap_or("none");
    let _ = writeln!(out, "Milestone: {milestone} ({run_state})");

    let _ = writeln!(out, "\nNeeds you ({})", state.needs_you.len());
    for item in &state.needs_you {
        let _ = writeln!(out, "  {} - {}", issue_line(&item.issue), item.reason);
    }

    let _ = writeln!(out, "\nRunning now");
    match &state.running {
        Some(running) => {
            let step = match running.step {
                Step::Implement => "implement",
                Step::Review => "review",
                Step::Ci => "CI",
            };
            let minutes = now.saturating_sub(running.step_started_at) / 60;
            let _ = writeln!(
                out,
                "  {} - {step}, {minutes} min",
                issue_line(&running.issue)
            );
        }
        None => {
            let _ = writeln!(out, "  nothing");
        }
    }

    for (name, issues) in [
        ("Ready next", &state.ready_next),
        ("Waiting for your merge", &state.waiting_for_merge),
        ("Blocked", &state.blocked),
        ("Done", &state.done),
    ] {
        let _ = writeln!(out, "\n{name} ({})", issues.len());
        for issue in issues {
            let _ = writeln!(out, "  {}", issue_line(issue));
        }
    }
    out
}

fn issue_line(issue: &IssueRef) -> String {
    format!("#{} {}", issue.number, issue.title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NeedsYouItem, RunningIssue};

    fn issue(number: u64, title: &str) -> IssueRef {
        IssueRef {
            number,
            title: title.to_owned(),
            url: format!("https://github.com/o/r/issues/{number}"),
        }
    }

    #[test]
    fn status_lists_the_groups_in_dashboard_order() {
        let state = DashboardState {
            milestone: Some("M1".to_owned()),
            run_state: RunState::Running,
            needs_you: vec![NeedsYouItem {
                issue: issue(3, "Fix the build"),
                reason: "question asked".to_owned(),
            }],
            running: Some(RunningIssue {
                issue: issue(5, "Add the picker"),
                step: Step::Review,
                step_started_at: 1_000,
            }),
            ready_next: vec![issue(6, "Add the store")],
            ..DashboardState::default()
        };
        let text = render_status(&state, 1_000 + 4 * 60);
        assert!(text.starts_with("Milestone: M1 (running)\n"));
        assert!(text.contains("  #3 Fix the build - question asked\n"));
        assert!(text.contains("  #5 Add the picker - review, 4 min\n"));
        assert!(text.contains("Ready next (1)\n  #6 Add the store\n"));
        let order = [
            "Needs you",
            "Running now",
            "Ready next",
            "Waiting for your merge",
            "Blocked",
            "Done",
        ];
        let positions: Vec<usize> = order.iter().map(|name| text.find(name).unwrap()).collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn status_says_when_nothing_runs() {
        let text = render_status(&DashboardState::default(), 0);
        assert!(text.contains("Milestone: none (idle)"));
        assert!(text.contains("Running now\n  nothing\n"));
    }
}
