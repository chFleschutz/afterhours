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
    if let Some(error) = &state.github_error {
        let _ = writeln!(out, "GitHub read failed: {error}");
    }
    if let Some(synced_at) = state.synced_at {
        let minutes = now.saturating_sub(synced_at) / 60;
        let _ = writeln!(out, "Read from GitHub {minutes} min ago");
    }

    let _ = writeln!(out, "\nNeeds you ({})", state.needs_you.len());
    for item in &state.needs_you {
        let _ = writeln!(out, "  {}", issue_line(&item.issue, Some(&item.reason)));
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
            let mut detail = format!("{step}, {minutes} min");
            if let Some(until) = running.waiting_for_limit_until {
                let left = until.saturating_sub(now).div_ceil(60);
                let _ = write!(detail, ", waiting for limit reset ({left} min)");
            }
            let _ = writeln!(out, "  {}", issue_line(&running.issue, Some(&detail)));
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
            let _ = writeln!(out, "  {}", issue_line(issue, None));
        }
    }
    out
}

/// One issue: number, title, its PR, note and `detail`, then its link (the PR's when there
/// is one), so the terminal can open it.
fn issue_line(issue: &IssueRef, detail: Option<&str>) -> String {
    let mut line = format!("#{} {}", issue.number, issue.title);
    if let Some(pr) = &issue.pr {
        let _ = write!(line, " - PR #{}", pr.number);
    }
    for text in issue.note.as_deref().into_iter().chain(detail) {
        let _ = write!(line, " - {text}");
    }
    let url = issue.pr.as_ref().map_or(&issue.url, |pr| &pr.url);
    let _ = write!(line, "  {url}");
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NeedsYouItem, PrLink, RunningIssue};

    fn issue(number: u64, title: &str) -> IssueRef {
        IssueRef::new(
            number,
            title,
            format!("https://github.com/o/r/issues/{number}"),
        )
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
                transcript: None,
                waiting_for_limit_until: None,
            }),
            ready_next: vec![issue(6, "Add the store")],
            ..DashboardState::default()
        };
        let text = render_status(&state, 1_000 + 4 * 60);
        assert!(text.starts_with("Milestone: M1 (running)\n"));
        assert!(
            text.contains("  #3 Fix the build - question asked  https://github.com/o/r/issues/3\n")
        );
        assert!(
            text.contains("  #5 Add the picker - review, 4 min  https://github.com/o/r/issues/5\n")
        );
        assert!(
            text.contains("Ready next (1)\n  #6 Add the store  https://github.com/o/r/issues/6\n")
        );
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
    fn status_shows_prs_notes_and_the_github_read() {
        let state = DashboardState {
            milestone: Some("M1".to_owned()),
            waiting_for_merge: vec![IssueRef {
                pr: Some(PrLink {
                    number: 9,
                    url: "https://github.com/o/r/pull/9".to_owned(),
                }),
                ..issue(2, "Add the reader")
            }],
            blocked: vec![IssueRef {
                note: Some("blocked by #2".to_owned()),
                ..issue(5, "Run issues")
            }],
            synced_at: Some(100),
            github_error: Some("GitHub answered 502".to_owned()),
            ..DashboardState::default()
        };
        let text = render_status(&state, 100 + 3 * 60);
        assert!(text.contains("GitHub read failed: GitHub answered 502\n"));
        assert!(text.contains("Read from GitHub 3 min ago\n"));
        assert!(text.contains("  #2 Add the reader - PR #9  https://github.com/o/r/pull/9\n"));
        assert!(
            text.contains("  #5 Run issues - blocked by #2  https://github.com/o/r/issues/5\n")
        );
    }

    #[test]
    fn status_shows_a_wait_for_the_usage_limit() {
        let state = DashboardState {
            running: Some(RunningIssue {
                issue: issue(5, "Add the picker"),
                step: Step::Implement,
                step_started_at: 0,
                transcript: Some("/api/transcripts/5/implement-1.jsonl".to_owned()),
                waiting_for_limit_until: Some(600 + 20 * 60),
            }),
            ..DashboardState::default()
        };
        let text = render_status(&state, 600);
        assert!(
            text.contains("implement, 10 min, waiting for limit reset (20 min)"),
            "{text}"
        );
    }

    #[test]
    fn status_says_when_nothing_runs() {
        let text = render_status(&DashboardState::default(), 0);
        assert!(text.contains("Milestone: none (idle)"));
        assert!(text.contains("Running now\n  nothing\n"));
    }
}
