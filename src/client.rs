//! The CLI side: calls the daemon's localhost API and renders the terminal status view.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::bail;

use crate::model::{
    DashboardState, IssueRef, MilestoneState, MoveRequest, NeedsYouItem, NeedsYouKind,
    ParallelRequest, QueueRequest, ReplyRequest, RunState, StartRequest, Step, StepEntry,
    StepOutcome, StopRequest,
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

    /// Runs the pipeline, with `milestone` queued first when it is not yet.
    pub async fn start(&self, milestone: Option<String>) -> anyhow::Result<()> {
        self.command("/api/start", &StartRequest { milestone })
            .await
    }

    pub async fn queue_add(&self, milestone: String) -> anyhow::Result<()> {
        self.command("/api/queue/add", &QueueRequest { milestone })
            .await
    }

    pub async fn queue_remove(&self, milestone: String) -> anyhow::Result<()> {
        self.command("/api/queue/remove", &QueueRequest { milestone })
            .await
    }

    /// Puts a queued milestone first.
    pub async fn queue_first(&self, milestone: String) -> anyhow::Result<()> {
        self.command("/api/queue/move", &MoveRequest { milestone, to: 0 })
            .await
    }

    pub async fn parallel(&self, issues: u32) -> anyhow::Result<()> {
        self.command("/api/parallel", &ParallelRequest { issues })
            .await
    }

    /// Hands an issue back with a message for its session.
    pub async fn reply(&self, issue: u64, text: String) -> anyhow::Result<()> {
        self.command(
            &format!("/api/issues/{issue}/reply"),
            &ReplyRequest { text },
        )
        .await
    }

    async fn command(&self, path: &str, body: &impl serde::Serialize) -> anyhow::Result<()> {
        self.finish(self.http.post(self.url(path)).json(body)).await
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

    /// Stops one issue's session, or everything.
    pub async fn stop(&self, issue: Option<u64>) -> anyhow::Result<()> {
        self.command("/api/stop", &StopRequest { issue }).await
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

/// What `start`, `pause`, `stop`, `queue`, `parallel` and `hand-back` print once the daemon
/// took them: what happens now.
pub fn render_answer(state: &DashboardState) -> String {
    let queue = match state.queue()[..] {
        [] => "no milestone".to_owned(),
        ref titles => titles.join(", then "),
    };
    let running: Vec<String> = state
        .running
        .iter()
        .map(|r| format!("#{}", r.issue.number))
        .collect();
    let now = running.join(", ");
    match state.run_state {
        RunState::Pausing if running.is_empty() => {
            "Pausing: the interrupted issues go on once GitHub is read, then nothing new starts.\n"
                .to_owned()
        }
        RunState::Pausing => {
            format!("Pausing: {now} will finish first, then nothing new starts.\n")
        }
        RunState::Running if running.is_empty() => format!("Running on {queue}.\n"),
        RunState::Running => format!("Running on {queue}: {now} now.\n"),
        RunState::Paused => format!("Paused on {queue}.\n"),
        RunState::Stopped => format!("Stopped on {queue}.\n"),
        RunState::Idle if state.milestones.is_empty() => "Nothing is queued.\n".to_owned(),
        RunState::Idle => format!("Not started. Queued: {queue}.\n"),
    }
}

/// Renders the dashboard as plain text: what needs the owner, what runs, then each queued
/// milestone with all its issues.
pub fn render_status(state: &DashboardState, now: u64) -> String {
    let mut out = String::new();
    let run_state = match state.run_state {
        RunState::Idle => "Not started",
        RunState::Running => "Running",
        RunState::Pausing => "Pausing after the running issues",
        RunState::Paused => "Paused",
        RunState::Stopped => "Stopped",
    };
    let at_once = match state.parallel {
        1 => "1 issue at a time".to_owned(),
        n => format!("{n} issues at once"),
    };
    let _ = writeln!(out, "{run_state}, {at_once}");

    let _ = writeln!(out, "\nNeeds you ({})", state.needs_you.len());
    for item in &state.needs_you {
        let _ = writeln!(out, "  {}", issue_line(&item.issue, Some(&item.reason)));
        for line in item.question.iter().flat_map(|question| question.lines()) {
            let _ = writeln!(out, "      | {line}");
        }
        if let Some(next) = what_next(item) {
            let _ = writeln!(out, "      {next}");
        }
    }

    let _ = writeln!(out, "\nRunning now ({})", state.running.len());
    for running in &state.running {
        let step = step_label(running.step);
        let minutes = now.saturating_sub(running.step_started_at) / 60;
        let mut detail = format!("{step}, {minutes} min");
        if let Some(until) = running.waiting_for_limit_until {
            let left = until.saturating_sub(now).div_ceil(60);
            let _ = write!(detail, ", waiting for limit reset ({left} min)");
        }
        let _ = writeln!(out, "  {}", issue_line(&running.issue, Some(&detail)));
    }

    if state.milestones.is_empty() {
        let _ = writeln!(out, "\nNo milestone is queued");
    }
    for milestone in &state.milestones {
        render_milestone(&mut out, milestone, now);
    }
    out
}

fn render_milestone(out: &mut String, milestone: &MilestoneState, now: u64) {
    let done = milestone.done.len();
    let _ = writeln!(
        out,
        "\nMilestone {}: {done} of {} issues done",
        milestone.title,
        done + milestone.open_issues.len()
    );
    if let Some(error) = &milestone.github_error {
        let _ = writeln!(out, "  GitHub read failed: {error}");
    }
    match milestone.synced_at {
        Some(at) => {
            let _ = writeln!(out, "  Read from GitHub {}", ago(now.saturating_sub(at)));
        }
        None => {
            let _ = writeln!(out, "  Not read from GitHub yet");
        }
    }
    if let Some(hold) = milestone.hold {
        let _ = writeln!(
            out,
            "  Nothing new starts: {} (the limit is {}). Merge or close one to go on.",
            hold.reason(),
            hold.limit
        );
    }
    for (name, issues) in [
        ("Waiting for your merge", &milestone.waiting_for_merge),
        ("Ready next", &milestone.ready_next),
        ("Blocked", &milestone.blocked),
        ("Not queued", &milestone.not_queued),
        ("Done", &milestone.done),
    ] {
        if issues.is_empty() {
            continue;
        }
        let _ = writeln!(out, "  {name} ({})", issues.len());
        for issue in issues {
            let _ = writeln!(out, "    {}", issue_line(issue, None));
        }
    }
}

/// What the owner can do about a "needs you" item, when its reason does not say.
fn what_next(item: &NeedsYouItem) -> Option<String> {
    let issue = item.issue.number;
    match item.kind {
        NeedsYouKind::Question => Some(format!(
            "to answer it: afterhours reply {issue} \"<your answer>\""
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

    /// A state with this one milestone.
    fn on(milestone: MilestoneState) -> DashboardState {
        DashboardState {
            milestones: vec![milestone],
            ..DashboardState::default()
        }
    }

    fn issue(number: u64, title: &str) -> IssueRef {
        IssueRef::new(
            number,
            title,
            format!("https://github.com/o/r/issues/{number}"),
        )
    }

    #[test]
    fn status_lists_what_needs_the_owner_what_runs_and_every_milestone() {
        let state = DashboardState {
            run_state: RunState::Running,
            parallel: 2,
            needs_you: vec![NeedsYouItem {
                issue: issue(3, "Fix the build"),
                kind: NeedsYouKind::Question,
                reason: "question asked".to_owned(),
                question: Some("Which one?\nA or B".to_owned()),
            }],
            running: vec![RunningIssue {
                issue: issue(5, "Add the picker"),
                step: Step::Review,
                step_started_at: 1_000,
                transcript: None,
                waiting_for_limit_until: None,
            }],
            milestones: vec![
                MilestoneState {
                    ready_next: vec![issue(6, "Add the store")],
                    open_issues: vec![3, 5, 6],
                    done: vec![issue(1, "Start")],
                    ..MilestoneState::new("M1")
                },
                MilestoneState::new("M2"),
            ],
            talks: Vec::new(),
        };
        let text = render_status(&state, 1_000 + 4 * 60);
        let order = [
            "Running, 2 issues at once\n",
            "Needs you (1)\n  #3 Fix the build - question asked  https://github.com/o/r/issues/3\n",
            "      | Which one?\n      | A or B\n",
            "afterhours reply 3",
            "Running now (1)\n  #5 Add the picker - review, 4 min  https://github.com/o/r/issues/5\n",
            "Milestone M1: 1 of 4 issues done\n",
            "  Ready next (1)\n    #6 Add the store  https://github.com/o/r/issues/6\n",
            "  Done (1)\n",
            "Milestone M2: 0 of 0 issues done\n",
        ];
        let positions: Vec<Option<usize>> = order.iter().map(|part| text.find(part)).collect();
        assert!(positions.iter().all(Option::is_some), "{text}");
        assert!(positions.is_sorted(), "{text}");
    }

    #[test]
    fn status_shows_prs_notes_and_the_github_read() {
        let state = on(MilestoneState {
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
            ..MilestoneState::new("M1")
        });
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
        let state = on(MilestoneState {
            hold: Some(crate::model::ReviewHold {
                waiting: 3,
                limit: 3,
            }),
            ready_next: vec![issue(6, "Add the store")],
            ..MilestoneState::new("M1")
        });
        let text = render_status(&state, 0);
        assert!(
            text.contains("Nothing new starts: 3 PRs wait for your review (the limit is 3)."),
            "{text}"
        );
    }

    #[test]
    fn a_command_answers_with_what_happens_now() {
        let mut state = on(MilestoneState::new("M1"));
        assert_eq!(render_answer(&state), "Not started. Queued: M1.\n");
        state.run_state = RunState::Running;
        state.milestones.push(MilestoneState::new("M2"));
        assert_eq!(render_answer(&state), "Running on M1, then M2.\n");
        for number in [5, 6] {
            state.running.push(RunningIssue {
                issue: issue(number, "Add the picker"),
                step: Step::Review,
                step_started_at: 0,
                transcript: None,
                waiting_for_limit_until: None,
            });
        }
        assert_eq!(
            render_answer(&state),
            "Running on M1, then M2: #5, #6 now.\n"
        );
        state.run_state = RunState::Pausing;
        assert_eq!(
            render_answer(&state),
            "Pausing: #5, #6 will finish first, then nothing new starts.\n"
        );
    }

    #[test]
    fn status_shows_a_wait_for_the_usage_limit() {
        let state = DashboardState {
            running: vec![RunningIssue {
                issue: issue(5, "Add the picker"),
                step: Step::Implement,
                step_started_at: 0,
                transcript: Some("/api/transcripts/5/implement-1.jsonl".to_owned()),
                waiting_for_limit_until: Some(600 + 20 * 60),
            }],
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
        assert!(text.starts_with("Not started, 1 issue at a time\n"));
        assert!(text.contains("Running now (0)\n"));
        assert!(text.contains("No milestone is queued\n"));
    }
}
