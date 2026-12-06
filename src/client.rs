//! The CLI side: calls the daemon's localhost API and renders the terminal status view.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde_json::Value;

use crate::model::{
    DashboardState, IssueRef, RunState, StartRequest, Step, StepEntry, StepOutcome,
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
            .with_context(|| self.unreachable())?;
        Ok(response.error_for_status()?.json().await?)
    }

    /// The text an API path serves, such as a transcript.
    pub async fn text(&self, path: &str) -> anyhow::Result<String> {
        let response = self
            .http
            .get(self.url(path))
            .send()
            .await
            .with_context(|| self.unreachable())?;
        Ok(response.error_for_status()?.text().await?)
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

/// How long ago, roughly: "5 min ago", "3 h ago", "2 d ago".
fn ago(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes < 60 {
        format!("{minutes} min ago")
    } else if minutes < 48 * 60 {
        format!("{} h ago", minutes / 60)
    } else {
        format!("{} d ago", minutes / (24 * 60))
    }
}

/// A `claude` stream-json transcript as readable text: the assistant's words, each tool
/// call with its main argument, the first line of each tool result, and the session's
/// result. Lines that are not JSON (`setup.log`) are kept as they are.
pub fn render_transcript(jsonl: &str) -> String {
    let mut out = String::new();
    for line in jsonl.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            let _ = writeln!(out, "{line}");
            continue;
        };
        let content = event["message"]["content"].as_array();
        match event["type"].as_str() {
            Some("system") if event["subtype"] == "init" => {
                let model = event["model"].as_str().unwrap_or("?");
                let _ = writeln!(out, "-- session started ({model})");
            }
            Some("assistant") => {
                for block in content.into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            let text = block["text"].as_str().unwrap_or_default().trim();
                            if !text.is_empty() {
                                let _ = writeln!(out, "{text}");
                            }
                        }
                        Some("tool_use") => {
                            let name = block["name"].as_str().unwrap_or("tool");
                            let _ = writeln!(out, "> {name} {}", tool_argument(&block["input"]));
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for block in content.into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        let text = first_line(&tool_result_text(&block["content"]));
                        let mark = if block["is_error"] == true {
                            "error: "
                        } else {
                            ""
                        };
                        let _ = writeln!(out, "  < {mark}{text}");
                    }
                }
            }
            Some("rate_limit_event") if event["rate_limit_info"]["status"] == "rejected" => {
                let _ = writeln!(out, "-- usage limit reached");
            }
            Some("result") => {
                let subtype = event["subtype"].as_str().unwrap_or("?");
                let _ = writeln!(out, "-- result: {subtype}");
                if let Some(text) = event["result"].as_str() {
                    let _ = writeln!(out, "{}", text.trim());
                }
            }
            _ => {}
        }
    }
    out
}

/// What a tool call is about: its command, file, pattern or URL, else its input as JSON.
fn tool_argument(input: &Value) -> String {
    for key in [
        "command",
        "file_path",
        "pattern",
        "url",
        "description",
        "skill",
    ] {
        if let Some(text) = input[key].as_str() {
            return shorten(text);
        }
    }
    shorten(&input.to_string())
}

fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn first_line(text: &str) -> String {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let first = shorten(lines.next().unwrap_or_default().trim());
    match lines.count() {
        0 => first,
        more => format!("{first} (+{more} lines)"),
    }
}

/// At most 160 characters, on one line.
fn shorten(text: &str) -> String {
    let one_line = text.replace(['\r', '\n'], " ");
    if one_line.chars().count() <= 160 {
        return one_line;
    }
    let cut: String = one_line.chars().take(159).collect();
    format!("{cut}…")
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
    fn a_transcript_reads_as_text() {
        let jsonl = [
            r#"{"type":"system","subtype":"init","model":"claude-opus-5-5","session_id":"s"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the issue."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"gh issue view 7","description":"Read it"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"title: Notify\nstate: OPEN\nbody"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"C:/repo/src/main.rs"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":[{"type":"text","text":"File does not exist."}]}]}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
            r#"{"type":"result","subtype":"success","result":"Opened PR #12."}"#,
            "",
        ]
        .join("\n");
        assert_eq!(
            render_transcript(&jsonl),
            "-- session started (claude-opus-5-5)\n\
             Reading the issue.\n\
             > Bash gh issue view 7\n  \
             < title: Notify (+2 lines)\n\
             > Read C:/repo/src/main.rs\n  \
             < error: File does not exist.\n\
             -- result: success\n\
             Opened PR #12.\n"
        );
    }

    #[test]
    fn the_recorded_streams_render() {
        let success =
            render_transcript(include_str!("../tests/fixtures/stream-json/success.jsonl"));
        assert!(
            success.starts_with("-- session started (claude-haiku-5-5)\nok\n"),
            "{success}"
        );
        assert!(success.ends_with("-- result: success\nok\n"), "{success}");
        let error = render_transcript(include_str!(
            "../tests/fixtures/stream-json/error-result.jsonl"
        ));
        assert!(error.contains("-- result: error"), "{error}");
        assert_eq!(render_transcript("setup done\n"), "setup done\n");
        assert_eq!(shorten(&"x".repeat(200)).chars().count(), 160);
    }

    #[test]
    fn status_says_when_nothing_runs() {
        let text = render_status(&DashboardState::default(), 0);
        assert!(text.contains("Milestone: none (idle)"));
        assert!(text.contains("Running now\n  nothing\n"));
    }
}
