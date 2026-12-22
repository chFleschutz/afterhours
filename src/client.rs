//! The CLI side: calls the daemon's localhost API and renders the terminal status view.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::bail;

use crate::model::{
    DashboardState, IssueRef, NeedsYouKind, RunState, StartRequest, Step, StepEntry, StepOutcome,
};

/// A client of the daemon's API.
pub struct Client {
    base: String,
    http: reqwest::Client,
}

impl Client {
    pub fn new(base: String) -> Self {
        Self {
            base,
            // The daemon takes connections before it answers: at a logon it first waits for gh.
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(45))
                .build()
                .unwrap_or_default(),
        }
    }

    pub async fn state(&self) -> anyhow::Result<DashboardState> {
        let response = self
            .http
            .get(self.url("/api/state"))
            .send()
            .await
            .map_err(|error| self.unreachable(error))?;
        Ok(response.error_for_status()?.json().await?)
    }

    pub async fn start(&self, milestone: &str) -> anyhow::Result<()> {
        let body = StartRequest {
            milestone: milestone.to_owned(),
        };
        self.finish(self.http.post(self.url("/api/start")).json(&body))
            .await
    }

    /// The newest `limit` steps, of `issue` or of all, newest first.
    pub async fn steps(&self, issue: Option<u64>, limit: u32) -> anyhow::Result<Vec<StepEntry>> {
        let mut path = format!("/api/steps?limit={limit}");
        if let Some(issue) = issue {
            let _ = write!(path, "&issue={issue}");
        }
        let response = self
            .http
            .get(self.url(&path))
            .send()
            .await
            .map_err(|error| self.unreachable(error))?;
        Ok(response.error_for_status()?.json().await?)
    }

    /// The text an API path serves, such as a transcript.
    pub async fn text(&self, path: &str) -> anyhow::Result<String> {
        let response = self
            .http
            .get(self.url(path))
            .send()
            .await
            .map_err(|error| self.unreachable(error))?;
        Ok(response.error_for_status()?.text().await?)
    }

    pub async fn pause(&self) -> anyhow::Result<()> {
        self.finish(self.http.post(self.url("/api/pause"))).await
    }

    pub async fn stop(&self) -> anyhow::Result<()> {
        self.finish(self.http.post(self.url("/api/stop"))).await
    }

    /// Gives an issue back to the driver.
    pub async fn hand_back(&self, issue: u64) -> anyhow::Result<()> {
        let path = format!("/api/issues/{issue}/hand-back");
        self.finish(self.http.post(self.url(&path))).await
    }

    async fn finish(&self, request: reqwest::RequestBuilder) -> anyhow::Result<()> {
        let response = request
            .send()
            .await
            .map_err(|error| self.unreachable(error))?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let reason = response.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::CONFLICT && !reason.is_empty() {
            bail!("{reason}");
        }
        bail!("the daemon answered {status}: {reason}")
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn unreachable(&self, error: reqwest::Error) -> anyhow::Error {
        let base = &self.base;
        let what = if error.is_timeout() && !error.is_connect() {
            format!("the daemon at {base} does not answer; it may still be starting")
        } else {
            format!("cannot reach the daemon at {base}; is `afterhours serve` running?")
        };
        anyhow::Error::new(error).context(what)
    }
}

/// The current time in Unix seconds.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// What `start`, `pause`, `stop` and `hand-back` print once the daemon took them: what
/// happens now.
pub fn render_answer(state: &DashboardState) -> String {
    let milestone = state.milestone.as_deref().unwrap_or("no milestone");
    match (&state.running, state.run_state) {
        (Some(running), RunState::Pausing) => format!(
            "Pausing: #{} finishes first, then nothing new starts.\n",
            running.issue.number
        ),
        (Some(running), _) => format!("Running on {milestone}: #{} now.\n", running.issue.number),
        (None, RunState::Running) => format!("Running on {milestone}.\n"),
        (None, RunState::Paused | RunState::Pausing) => format!("Paused on {milestone}.\n"),
        (None, RunState::Stopped) => format!("Stopped on {milestone}.\n"),
        (None, RunState::Idle) => "Nothing is launched.\n".to_owned(),
    }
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
        let read = ago(now.saturating_sub(synced_at));
        let _ = writeln!(out, "Read from GitHub {read}");
    }

    let _ = writeln!(out, "\nNeeds you ({})", state.needs_you.len());
    for item in &state.needs_you {
        let _ = writeln!(out, "  {}", issue_line(&item.issue, Some(&item.reason)));
        if let Some(next) = what_next(item.kind, item.issue.number) {
            let _ = writeln!(out, "      {next}");
        }
    }

    let _ = writeln!(out, "\nRunning now");
    match &state.running {
        Some(running) => {
            let step = step_label(running.step);
            let minutes = now.saturating_sub(running.step_started_at) / 60;
            let mut detail = format!("{step}, {minutes} min");
            if let Some(until) = running.waiting_for_limit_until {
                let left = until.saturating_sub(now).div_ceil(60);
                let _ = write!(detail, ", waiting for limit reset ({left} min)");
            }
            let _ = writeln!(out, "  {}", issue_line(&running.issue, Some(&detail)));
        }
        None => {
            let nothing = match state.hold {
                Some(hold) => format!(
                    "nothing: {} (the limit is {}). Merge or close one to go on.",
                    hold.reason(),
                    hold.limit
                ),
                None => "nothing".to_owned(),
            };
            let _ = writeln!(out, "  {nothing}");
        }
    }

    for (name, issues) in [
        ("Waiting for your merge", &state.waiting_for_merge),
        ("Ready next", &state.ready_next),
        ("Blocked", &state.blocked),
        ("Not queued", &state.not_queued),
        ("Done", &state.done),
    ] {
        let _ = writeln!(out, "\n{name} ({})", issues.len());
        for issue in issues {
            let _ = writeln!(out, "  {}", issue_line(issue, None));
        }
    }
    out
}

/// What the owner can do about a "needs you" item, when its reason does not say.
fn what_next(kind: NeedsYouKind, issue: u64) -> Option<String> {
    match kind {
        NeedsYouKind::Question => Some(format!(
            "once answered on the issue: afterhours hand-back {issue}"
        )),
        NeedsYouKind::Stopped => Some(format!("to go on with it: afterhours hand-back {issue}")),
        NeedsYouKind::Failed => Some(format!("to try again: afterhours hand-back {issue}")),
        NeedsYouKind::Paused => Some("to go on: afterhours start".to_owned()),
        NeedsYouKind::Comment | NeedsYouKind::MergeRefused | NeedsYouKind::WorktreeKept => None,
    }
}

fn step_label(step: Step) -> &'static str {
    match step {
        Step::Implement => "implement",
        Step::Review => "review",
        Step::Ci => "CI",
    }
}

/// The steps from the run log, oldest first: when each started, the issue, the step and
/// attempt, how long it ran and how it ended.
pub fn render_steps(newest_first: &[StepEntry], now: u64) -> String {
    if newest_first.is_empty() {
        return "No steps in the run log yet.\n".to_owned();
    }
    let mut out = String::new();
    for entry in newest_first.iter().rev() {
        let ago = ago(now.saturating_sub(entry.started_at));
        let ran = entry
            .ended_at
            .unwrap_or(now)
            .saturating_sub(entry.started_at)
            / 60;
        let end = match entry.outcome {
            Some(StepOutcome::Done) => "done",
            Some(StepOutcome::Stopped) => "stopped with a question",
            Some(StepOutcome::Failed) => "failed",
            Some(StepOutcome::Killed) => "killed",
            None if entry.ended_at.is_some() => "ended",
            None => "not ended",
        };
        let _ = writeln!(
            out,
            "{ago:>9}  #{} {} {} - {ran} min, {end}",
            entry.issue,
            step_label(entry.step),
            entry.attempt
        );
    }
    out
}

/// How long ago, roughly: "just now", "5 min ago", "3 h ago", "2 d ago".
fn ago(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes == 0 {
        "just now".to_owned()
    } else if minutes < 60 {
        format!("{minutes} min ago")
    } else if minutes < 48 * 60 {
        format!("{} h ago", minutes / 60)
    } else {
        format!("{} d ago", minutes / (24 * 60))
    }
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
                kind: NeedsYouKind::Question,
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
            "afterhours hand-back 3",
            "Running now",
            "Waiting for your merge",
            "Ready next",
            "Blocked",
            "Not queued",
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
    fn status_says_that_prs_hold_the_next_issue_back() {
        let state = DashboardState {
            run_state: RunState::Running,
            hold: Some(crate::model::ReviewHold {
                waiting: 3,
                limit: 3,
            }),
            ready_next: vec![issue(6, "Add the store")],
            ..DashboardState::default()
        };
        let text = render_status(&state, 0);
        assert!(
            text.contains("Running now\n  nothing: 3 PRs wait for your review (the limit is 3)."),
            "{text}"
        );
    }

    #[test]
    fn a_command_answers_with_what_happens_now() {
        let mut state = DashboardState {
            milestone: Some("M1".to_owned()),
            run_state: RunState::Running,
            ..DashboardState::default()
        };
        assert_eq!(render_answer(&state), "Running on M1.\n");
        state.running = Some(RunningIssue {
            issue: issue(5, "Add the picker"),
            step: Step::Review,
            step_started_at: 0,
            transcript: None,
            waiting_for_limit_until: None,
        });
        state.run_state = RunState::Pausing;
        assert_eq!(
            render_answer(&state),
            "Pausing: #5 finishes first, then nothing new starts.\n"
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

    fn entry(issue: u64, step: Step, started_at: u64, ended_at: Option<u64>) -> StepEntry {
        StepEntry {
            issue,
            step,
            attempt: 1,
            started_at,
            ended_at,
            outcome: ended_at.map(|_| StepOutcome::Done),
            transcript: None,
        }
    }

    #[test]
    fn steps_read_oldest_first_with_age_duration_and_end() {
        let now = 10 * 3600;
        let newest_first = [
            entry(8, Step::Implement, now - 5 * 60, None),
            StepEntry {
                attempt: 2,
                outcome: Some(StepOutcome::Failed),
                ..entry(7, Step::Ci, now - 3 * 3600, Some(now - 3 * 3600 + 25 * 60))
            },
        ];
        assert_eq!(
            render_steps(&newest_first, now),
            "  3 h ago  #7 CI 2 - 25 min, failed\n5 min ago  #8 implement 1 - 5 min, not ended\n"
        );
        assert_eq!(render_steps(&[], now), "No steps in the run log yet.\n");
    }

    #[test]
    fn status_says_when_nothing_runs() {
        let text = render_status(&DashboardState::default(), 0);
        assert!(text.contains("Milestone: none (idle)"));
        assert!(text.contains("Running now\n  nothing\n"));
    }
}
