//! Phone pushes through ntfy: one HTTP POST per new "needs you" item, per PR that starts to
//! wait for the owner, per pause, when waiting PRs hold the next issue back and when the
//! milestone is done. Each links to the dashboard.
//!
//! [`Watcher::pushes`] is the rule: it compares two dashboard states and remembers which PRs
//! the owner heard of. [`spawn`] runs it on every state change the driver publishes and hands
//! each push to a [`Notifier`]. A failed push is logged and dropped; the driver never waits
//! for one.
//!
//! A milestone's first read from GitHub (after the daemon's start, or once it is queued) is the
//! baseline: what it lists is already known, so it pushes nothing.
//!
//! Design doc: "Stack and structure" (Phone push).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::json;
use tokio::sync::watch;

use crate::model::{DashboardState, MilestoneState, NeedsYouItem, NeedsYouKind, RunState};
use crate::pipeline::PAUSED_AFTER_FAILURES;

/// One push to the phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Push {
    pub title: String,
    pub message: String,
    /// Opened when the push is tapped.
    pub click: Option<String>,
}

/// Sends pushes.
pub trait Notifier: Send + Sync + 'static {
    fn push(&self, push: &Push) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// Which PRs the owner already heard of.
#[derive(Debug, Default)]
pub struct Watcher {
    /// `(issue, PR)` of every PR announced since its issue last ran. One can leave the group
    /// for a moment while GitHub works out whether it can merge.
    announced: HashSet<(u64, u64)>,
    /// By milestone, the PRs that waited when its last hold was announced, or at its baseline.
    held: HashMap<String, HashSet<u64>>,
    /// The milestones whose end was announced, or that were done at their baseline.
    finished: HashSet<String>,
}

impl Watcher {
    /// The pushes for the change from `before` to `after`: one per new "needs you" item, one
    /// per PR that now waits for the owner's merge, one when the pipeline paused, and per
    /// milestone one when it begins to wait for the owner's reviews and one when it is done.
    /// Taps open `dashboard_url`, or the issue or PR when it is unset.
    pub fn pushes(
        &mut self,
        before: &DashboardState,
        after: &DashboardState,
        dashboard_url: Option<&str>,
    ) -> Vec<Push> {
        // Whether the first read of the milestone brought this state.
        let baseline = |title: Option<&str>| {
            title
                .and_then(|title| after.milestone(title))
                .is_some_and(|m| {
                    m.synced_at.is_some()
                        && before
                            .milestone(&m.title)
                            .is_none_or(|m| m.synced_at.is_none())
                })
        };
        let paused = after.run_state == RunState::Paused && before.run_state != RunState::Paused;
        let is_new = |item: &&NeedsYouItem| !before.needs_you.iter().any(|seen| same(seen, item));
        let click = |other: &str| dashboard_url.unwrap_or(other).to_owned();
        for running in &after.running {
            self.announced
                .retain(|(issue, _)| *issue != running.issue.number);
        }
        let mut out = Vec::new();
        for item in after.needs_you.iter().filter(is_new) {
            // The pause push says it.
            if item.kind == NeedsYouKind::Paused || baseline(item.issue.milestone.as_deref()) {
                continue;
            }
            let (title, what) = match &item.question {
                Some(question) => (
                    format!("#{} asks you something", item.issue.number),
                    shortened(question),
                ),
                None => (
                    format!("#{} needs you", item.issue.number),
                    item.reason.clone(),
                ),
            };
            out.push(Push {
                title,
                message: format!("{what}\n{}", item.issue.title),
                click: Some(click(&item.issue.url)),
            });
        }
        for milestone in &after.milestones {
            let baseline = baseline(Some(&milestone.title));
            let seen = before.milestone(&milestone.title);
            self.milestone_pushes(seen, milestone, baseline, after, dashboard_url, &mut out);
        }
        self.held
            .retain(|title, _| after.milestone(title).is_some());
        self.finished
            .retain(|title| after.milestone(title).is_some());
        if paused {
            // Issues that still ran when the failures came pushed the pause back.
            let after_failures = after
                .needs_you
                .iter()
                .any(|item| item.kind == NeedsYouKind::Paused);
            let message = if after_failures {
                PAUSED_AFTER_FAILURES.to_owned()
            } else {
                "paused as asked: start it again from the dashboard".to_owned()
            };
            out.push(Push {
                title: "afterhours paused".to_owned(),
                message,
                click: dashboard_url.map(str::to_owned),
            });
        }
        out
    }

    /// The pushes about one milestone's PRs and progress.
    fn milestone_pushes(
        &mut self,
        before: Option<&MilestoneState>,
        after: &MilestoneState,
        baseline: bool,
        state: &DashboardState,
        dashboard_url: Option<&str>,
        out: &mut Vec<Push>,
    ) {
        for issue in &after.waiting_for_merge {
            let Some(pr) = &issue.pr else { continue };
            if !self.announced.insert((issue.number, pr.number)) || baseline {
                continue;
            }
            let note = issue.note.as_deref().unwrap_or("ready for your review");
            out.push(Push {
                title: format!("PR #{} waits for your merge", pr.number),
                message: format!("{note}\n#{} {}", issue.number, issue.title),
                click: Some(dashboard_url.unwrap_or(&pr.url).to_owned()),
            });
        }
        // An issue that still runs, such as one in its last step, is not in the groups.
        let runs = state
            .running
            .iter()
            .any(|r| r.issue.milestone.as_ref() == Some(&after.title));
        if runs || !finished(after) {
            self.finished.remove(&after.title);
        } else if self.finished.insert(after.title.clone()) && !baseline {
            out.push(Push {
                title: format!("{} is done", after.title),
                message: format!("all {} issues are closed", after.done.len()),
                click: dashboard_url.map(str::to_owned),
            });
        }
        let waiting: HashSet<u64> = after
            .waiting_for_merge
            .iter()
            .filter_map(|issue| Some(issue.pr.as_ref()?.number))
            .collect();
        if baseline {
            self.held.insert(after.title.clone(), waiting.clone());
        }
        if let (None, Some(hold)) = (before.and_then(|m| m.hold), after.hold) {
            let held = self.held.entry(after.title.clone()).or_default();
            // The same PRs hold the next issue back again after every start.
            if !waiting.is_subset(held) {
                out.push(Push {
                    title: hold.reason(),
                    message: format!(
                        "no new issue of {} starts until you merge or close one",
                        after.title
                    ),
                    click: dashboard_url.map(str::to_owned),
                });
            }
            *held = waiting;
        }
    }
}

/// The start of a question, short enough for a push.
fn shortened(text: &str) -> String {
    const MOST: usize = 240;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= MOST {
        return text;
    }
    let start: String = text.chars().take(MOST).collect();
    format!("{}…", start.trim_end())
}

/// Whether every issue of the milestone is closed.
fn finished(milestone: &MilestoneState) -> bool {
    milestone.synced_at.is_some() && !milestone.done.is_empty() && milestone.open_issues.is_empty()
}

/// The same item, even when the issue's title, PR or note changed since.
fn same(a: &NeedsYouItem, b: &NeedsYouItem) -> bool {
    a.issue.number == b.issue.number && a.kind == b.kind && a.reason == b.reason
}

/// Watches the driver's state and sends [`Watcher::pushes`] through `notifier` until the driver
/// is gone. Runs on its own task, so a slow or failing push never holds the driver up.
pub fn spawn<N: Notifier>(
    mut state: watch::Receiver<DashboardState>,
    notifier: Arc<N>,
    dashboard_url: Option<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = state.borrow_and_update().clone();
        let mut watcher = Watcher::default();
        while state.changed().await.is_ok() {
            let next = state.borrow_and_update().clone();
            for push in watcher.pushes(&last, &next, dashboard_url.as_deref()) {
                if let Err(error) = notifier.push(&push).await {
                    tracing::warn!(title = %push.title, "push failed: {error:#}");
                }
            }
            last = next;
        }
    })
}

/// Publishes to an ntfy topic.
pub struct Ntfy {
    /// The server, e.g. `https://ntfy.sh`.
    server: String,
    topic: String,
    http: reqwest::Client,
}

impl Ntfy {
    /// `topic_url` is the topic's full URL, `https://ntfy.sh/<topic>`. It works like a
    /// password, so no error message repeats it.
    pub fn new(topic_url: &str) -> anyhow::Result<Self> {
        let (server, topic) = split_topic_url(topic_url)?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            server: server.to_owned(),
            topic: topic.to_owned(),
            http,
        })
    }
}

/// Splits `https://ntfy.sh/<topic>` into the server and the topic.
fn split_topic_url(url: &str) -> anyhow::Result<(&str, &str)> {
    let trimmed = url.trim().trim_end_matches('/');
    let Some((server, topic)) = trimmed.rsplit_once('/') else {
        bail!("ntfy_url must look like https://ntfy.sh/<topic>");
    };
    let has_scheme = server.starts_with("https://") || server.starts_with("http://");
    let has_host = server
        .split_once("://")
        .is_some_and(|(_, host)| !host.is_empty());
    if !has_scheme || !has_host || topic.is_empty() {
        bail!("ntfy_url must look like https://ntfy.sh/<topic>");
    }
    Ok((server, topic))
}

/// The JSON body ntfy takes at its server root. JSON, not headers, so titles that are not
/// ASCII arrive unchanged.
fn ntfy_body(topic: &str, push: &Push) -> serde_json::Value {
    let mut body = json!({
        "topic": topic,
        "title": push.title,
        "message": push.message,
    });
    if let Some(click) = &push.click {
        body["click"] = json!(click);
    }
    body
}

impl Notifier for Ntfy {
    async fn push(&self, push: &Push) -> anyhow::Result<()> {
        let response = self
            .http
            .post(&self.server)
            .json(&ntfy_body(&self.topic, push))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach ntfy")?;
        let status = response.status();
        if !status.is_success() {
            bail!("ntfy answered {status}");
        }
        Ok(())
    }
}

pub mod fake {
    use std::sync::Mutex;

    use super::*;

    /// Records every push; [`FakeNotifier::fail`] makes the next ones fail.
    #[derive(Default)]
    pub struct FakeNotifier {
        sent: Mutex<Vec<Push>>,
        failing: Mutex<bool>,
    }

    impl FakeNotifier {
        /// The pushes tried, in order, failed ones included.
        pub fn sent(&self) -> Vec<Push> {
            self.sent.lock().unwrap().clone()
        }

        pub fn fail(&self, failing: bool) {
            *self.failing.lock().unwrap() = failing;
        }
    }

    impl Notifier for FakeNotifier {
        async fn push(&self, push: &Push) -> anyhow::Result<()> {
            self.sent.lock().unwrap().push(push.clone());
            if *self.failing.lock().unwrap() {
                bail!("ntfy is down");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeNotifier;
    use super::*;
    use crate::model::{IssueRef, PrLink, ReviewHold, RunningIssue, Step};
    use crate::pipeline::{
        self, Command, Ending, Event, STOPPED_BY_OWNER, STOPPED_WITH_QUESTION, apply, apply_event,
    };

    const DASHBOARD: Option<&str> = Some("https://pc.tailnet.ts.net/");

    /// The pushes for one change, by a watcher that knew `before`.
    fn pushes(before: &DashboardState, after: &DashboardState, url: Option<&str>) -> Vec<Push> {
        let mut watcher = Watcher::default();
        watcher.pushes(&DashboardState::default(), before, url);
        watcher.pushes(before, after, url)
    }

    fn issue(number: u64) -> IssueRef {
        IssueRef {
            milestone: Some("M1".to_owned()),
            ..IssueRef::new(
                number,
                format!("Issue {number}"),
                format!("https://github.com/o/r/issues/{number}"),
            )
        }
    }

    /// Running on M1, read from GitHub, working on #7.
    fn running() -> DashboardState {
        DashboardState {
            run_state: RunState::Running,
            milestones: vec![MilestoneState {
                synced_at: Some(100),
                open_issues: vec![7],
                ..MilestoneState::new("M1")
            }],
            running: vec![RunningIssue {
                issue: issue(7),
                step: Step::Implement,
                step_started_at: 100,
                transcript: None,
                waiting_for_limit_until: None,
            }],
            ..DashboardState::default()
        }
    }

    fn after_event(before: &DashboardState, failures: &mut u32, event: Event) -> Vec<Push> {
        let mut after = before.clone();
        apply_event(&mut after, failures, event);
        pushes(before, &after, DASHBOARD)
    }

    #[test]
    fn a_stop_with_a_question_pushes_once_and_links_the_dashboard() {
        let before = running();
        let sent = after_event(
            &before,
            &mut 0,
            Event::IssueEnded {
                issue: issue(7),
                ending: Ending::Stopped(None),
            },
        );
        assert_eq!(
            sent,
            [Push {
                title: "#7 needs you".to_owned(),
                message: format!("{STOPPED_WITH_QUESTION}\nIssue 7"),
                click: DASHBOARD.map(str::to_owned),
            }]
        );
    }

    #[test]
    fn a_question_the_driver_could_read_is_in_the_push() {
        let ask = |question: String| {
            let ending = Ending::Stopped(Some(question));
            let ended = Event::IssueEnded {
                issue: issue(7),
                ending,
            };
            after_event(&running(), &mut 0, ended).remove(0)
        };
        let sent = ask("Which one?\n\n- red\n- blue".to_owned());
        assert_eq!(sent.title, "#7 asks you something");
        assert_eq!(sent.message, "Which one? - red - blue\nIssue 7");
        let long = ask("ü".repeat(900)).message;
        assert!(long.contains('…') && long.chars().count() < 260, "{long}");
    }

    #[test]
    fn a_milestone_queued_later_has_its_own_baseline() {
        let before = running();
        let mut queued = before.clone();
        apply(
            &mut queued,
            Command::Queue {
                milestone: "M2".to_owned(),
            },
        )
        .unwrap();
        let of_m2 = |number| IssueRef {
            milestone: Some("M2".to_owned()),
            ..with_pr(number, number + 100)
        };
        let mut read = queued.clone();
        read.milestones[1].synced_at = Some(200);
        read.milestones[1].waiting_for_merge.push(of_m2(20));
        let mut watcher = Watcher::default();
        assert!(watcher.pushes(&before, &queued, None).is_empty());
        assert!(watcher.pushes(&queued, &read, None).is_empty(), "known");
        let mut more = read.clone();
        more.milestones[0].waiting_for_merge.push(with_pr(1, 11));
        more.milestones[1].waiting_for_merge.push(of_m2(21));
        assert_eq!(watcher.pushes(&read, &more, None).len(), 2);
    }

    #[test]
    fn a_milestone_is_done_once_its_last_issue_no_longer_runs() {
        let mut before = running();
        before.milestones[0].open_issues.clear();
        before.milestones[0].done.push(issue(6));
        let mut watcher = Watcher::default();
        let earlier = running();
        assert!(watcher.pushes(&earlier, &before, None).is_empty());
        let mut after = before.clone();
        after.running.clear();
        assert_eq!(watcher.pushes(&before, &after, None).len(), 1);
        assert!(watcher.pushes(&after, &after.clone(), None).is_empty());
    }

    #[test]
    fn every_driver_item_pushes() {
        let failed = Event::IssueEnded {
            issue: issue(7),
            ending: Ending::Failed("CI still red".to_owned()),
        };
        let kept = Event::WorktreeKept {
            issue: issue(3),
            reason: "uncommitted changes".to_owned(),
        };
        let refused = Event::MergeRefused {
            issue: issue(4),
            reason: "GitHub refused the merge".to_owned(),
        };
        for event in [failed, kept, refused] {
            let sent = after_event(&running(), &mut 0, event.clone());
            assert_eq!(sent.len(), 1, "{event:?}");
        }
    }

    #[test]
    fn the_owners_stop_pushes_the_killed_issue() {
        let before = running();
        let mut after = before.clone();
        apply(&mut after, Command::Stop { issue: None }).unwrap();
        let sent = pushes(&before, &after, DASHBOARD);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].message, format!("{STOPPED_BY_OWNER}\nIssue 7"));
    }

    #[test]
    fn two_failures_push_one_pause_that_says_why() {
        let mut failures = 1;
        let before = running();
        let sent = after_event(
            &before,
            &mut failures,
            Event::IssueEnded {
                issue: issue(7),
                ending: Ending::Failed("no PR".to_owned()),
            },
        );
        let titles: Vec<&str> = sent.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["#7 needs you", "afterhours paused"]);
        assert_eq!(sent[1].message, PAUSED_AFTER_FAILURES);
        assert_eq!(sent[1].click.as_deref(), DASHBOARD);
    }

    #[test]
    fn a_pause_the_owner_asked_for_pushes_when_it_takes_effect() {
        let mut before = running();
        apply(&mut before, Command::Pause).unwrap();
        assert_eq!(before.run_state, RunState::Pausing);
        let sent = after_event(
            &before,
            &mut 0,
            Event::IssueEnded {
                issue: issue(7),
                ending: Ending::Done,
            },
        );
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].title, "afterhours paused");

        // Asking to pause pushes nothing yet; staying paused pushes nothing again.
        assert!(pushes(&running(), &before, DASHBOARD).is_empty());
        let mut paused = before.clone();
        paused.run_state = RunState::Paused;
        assert!(pushes(&paused, &paused.clone(), DASHBOARD).is_empty());
    }

    #[test]
    fn progress_and_known_items_push_nothing() {
        let before = running();
        let sent = after_event(
            &before,
            &mut 0,
            Event::StepStarted {
                issue: issue(7),
                step: Step::Review,
                at: 200,
                transcript: None,
            },
        );
        assert!(sent.is_empty());

        let mut flagged = running();
        flagged.needs_you.push(NeedsYouItem {
            issue: issue(5),
            kind: NeedsYouKind::Comment,
            reason: "a comment from someone else".to_owned(),
            question: None,
        });
        let mut renamed = flagged.clone();
        renamed.needs_you[0].issue.title = "Renamed".to_owned();
        renamed.milestones[0].synced_at = Some(200);
        assert!(pushes(&flagged, &renamed, DASHBOARD).is_empty());
    }

    #[test]
    fn the_first_read_is_the_baseline_and_later_reads_push() {
        let mut started = running();
        started.milestones[0].synced_at = None;
        let mut first = started.clone();
        first.milestones[0].synced_at = Some(100);
        first.needs_you.push(NeedsYouItem {
            issue: issue(5),
            kind: NeedsYouKind::Comment,
            reason: "comment from alice".to_owned(),
            question: None,
        });
        assert!(pushes(&started, &first, DASHBOARD).is_empty());

        let mut second = first.clone();
        second.milestones[0].synced_at = Some(200);
        second.needs_you.push(NeedsYouItem {
            issue: issue(6),
            kind: NeedsYouKind::Comment,
            reason: "comment from alice".to_owned(),
            question: None,
        });
        let sent = pushes(&first, &second, DASHBOARD);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].title, "#6 needs you");
    }

    fn with_pr(number: u64, pr: u64) -> IssueRef {
        IssueRef {
            pr: Some(PrLink {
                number: pr,
                url: format!("https://github.com/o/r/pull/{pr}"),
            }),
            ..issue(number)
        }
    }

    #[test]
    fn a_pr_that_starts_to_wait_pushes_once() {
        let before = running();
        let mut after = before.clone();
        after.running.clear();
        after.milestones[0].waiting_for_merge.push(with_pr(7, 12));
        let sent = pushes(&before, &after, None);
        assert_eq!(
            sent,
            [Push {
                title: "PR #12 waits for your merge".to_owned(),
                message: "ready for your review\n#7 Issue 7".to_owned(),
                click: Some("https://github.com/o/r/pull/12".to_owned()),
            }]
        );
        assert!(pushes(&after, &after.clone(), None).is_empty());

        // While GitHub works out whether it can merge, the PR leaves the group for a moment.
        let mut watcher = Watcher::default();
        assert_eq!(watcher.pushes(&before, &after, None).len(), 1);
        let mut undecided = after.clone();
        undecided.milestones[0].waiting_for_merge.clear();
        assert!(watcher.pushes(&after, &undecided, None).is_empty());
        assert!(watcher.pushes(&undecided, &after, None).is_empty());
        // Once #7 ran again its PR is news.
        assert!(watcher.pushes(&after, &before, None).is_empty());
        assert_eq!(watcher.pushes(&before, &after, None).len(), 1);
    }

    #[test]
    fn a_wait_for_reviews_pushes_once_when_it_starts() {
        let before = running();
        let mut held = before.clone();
        held.milestones[0].waiting_for_merge = (1..=3).map(|n| with_pr(n, 10 + n)).collect();
        apply_event(
            &mut held,
            &mut 0,
            Event::Holds(vec![(
                "M1".to_owned(),
                ReviewHold {
                    waiting: 3,
                    limit: 3,
                },
            )]),
        );
        let sent = pushes(&before, &held, DASHBOARD);
        let titles: Vec<&str> = sent.iter().map(|push| push.title.as_str()).collect();
        assert_eq!(titles.len(), 4, "{titles:?}");
        assert_eq!(titles[3], "3 PRs wait for your review");

        // After a restart or a pause the same PRs hold the next issue back: no news.
        let mut read = held.clone();
        read.milestones[0].hold = None;
        assert!(pushes(&read, &held, DASHBOARD).is_empty());

        // Another PR while the wait goes on is no new wait.
        let mut more = held.clone();
        more.milestones[0].hold = Some(ReviewHold {
            waiting: 4,
            limit: 3,
        });
        assert!(pushes(&held, &more, DASHBOARD).is_empty());
        assert!(pushes(&more, &before, DASHBOARD).is_empty());
    }

    #[test]
    fn the_last_issue_to_close_pushes_that_the_milestone_is_done() {
        let mut before = running();
        before.running.clear();
        before.milestones[0].waiting_for_merge.push(with_pr(7, 12));
        // An item about an issue of another milestone does not matter.
        before.needs_you.push(NeedsYouItem {
            issue: issue(99),
            kind: NeedsYouKind::Failed,
            reason: "no PR".to_owned(),
            question: None,
        });
        let mut after = before.clone();
        after.milestones[0].waiting_for_merge.clear();
        after.milestones[0].open_issues.clear();
        after.milestones[0].done.push(with_pr(7, 12));
        let sent = pushes(&before, &after, DASHBOARD);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].title, "M1 is done");
        assert_eq!(sent[0].message, "all 1 issues are closed");

        let mut open = after.clone();
        open.milestones[0].open_issues.push(8);
        assert!(pushes(&before, &open, DASHBOARD).is_empty());
    }

    #[test]
    fn without_a_dashboard_url_an_item_links_its_issue() {
        let before = running();
        let mut after = before.clone();
        apply(&mut after, Command::Stop { issue: None }).unwrap();
        let sent = pushes(&before, &after, None);
        assert_eq!(
            sent[0].click.as_deref(),
            Some("https://github.com/o/r/issues/7")
        );
    }

    #[test]
    fn the_topic_url_splits_into_server_and_topic() {
        assert_eq!(
            split_topic_url("https://ntfy.sh/abc-123").unwrap(),
            ("https://ntfy.sh", "abc-123")
        );
        assert_eq!(
            split_topic_url(" http://pc:8080/sub/topic/ ").unwrap(),
            ("http://pc:8080/sub", "topic")
        );
        for bad in ["ntfy.sh/topic", "https://ntfy.sh/", "https://topic", ""] {
            assert!(split_topic_url(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_body_carries_title_message_and_click() {
        let push = Push {
            title: "#7 needs you — ünïcode".to_owned(),
            message: "why".to_owned(),
            click: Some("https://pc/".to_owned()),
        };
        assert_eq!(
            ntfy_body("t", &push),
            json!({"topic": "t", "title": "#7 needs you — ünïcode", "message": "why", "click": "https://pc/"})
        );
        let no_click = Push {
            click: None,
            ..push
        };
        assert!(ntfy_body("t", &no_click).get("click").is_none());
    }

    fn driver(github: Arc<crate::github::fake::FakeGithub>) -> pipeline::Handle {
        use crate::runner::fake::FakeRunner;
        use crate::store::Store;
        use crate::worktree::fake::FakeWorkspace;
        let config = pipeline::DriverConfig {
            owner: "owner".to_owned(),
            interval: Duration::from_millis(20),
            step_timeout: Duration::from_secs(60),
            plugin_dir: "plugin".into(),
            data_dir: "data".into(),
            no_checks_grace: Duration::from_secs(60),
            no_auto_merge_labels: Vec::new(),
            merge_method: crate::github::MergeMethod::Merge,
            implement: crate::config::DEFAULT_IMPLEMENT.to_owned(),
            max_waiting_prs: 3,
        };
        pipeline::spawn(
            DashboardState::default(),
            Store::open_in_memory().unwrap(),
            github,
            Arc::new(FakeRunner::default()),
            Arc::new(FakeWorkspace::default()),
            config,
        )
    }

    async fn wait_for_pushes(notifier: &FakeNotifier, count: usize) -> Vec<Push> {
        for _ in 0..500 {
            let sent = notifier.sent();
            if sent.len() >= count {
                return sent;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("expected {count} pushes, got {:?}", notifier.sent());
    }

    /// Not ready (`needs-design`), with a comment from someone else: in "needs you".
    fn flagged(number: u64) -> crate::github::Issue {
        let mut issue = crate::github::fake::issue(number, "owner");
        issue.labels.push("needs-design".to_owned());
        issue.comment_authors.push("alice".to_owned());
        issue
    }

    #[tokio::test]
    async fn the_driver_pushes_new_items_and_a_pause_even_after_a_failed_push() {
        let github = Arc::new(crate::github::fake::FakeGithub::with(
            "M1",
            vec![flagged(1)],
        ));
        let driver = driver(Arc::clone(&github));
        let notifier = Arc::new(FakeNotifier::default());
        spawn(driver.subscribe(), Arc::clone(&notifier), None);
        notifier.fail(true);

        driver
            .send(Command::Start {
                milestone: Some("M1".to_owned()),
            })
            .await
            .unwrap();
        let mut synced = driver.subscribe();
        synced
            .wait_for(|state| state.milestones[0].synced_at.is_some())
            .await
            .unwrap();

        // #1 was there at the first read; #2 shows up later. Its push fails.
        github.set("M1", vec![flagged(1), flagged(2)]);
        let sent = wait_for_pushes(&notifier, 1).await;
        assert_eq!(sent[0].title, "#2 needs you");

        notifier.fail(false);
        driver.send(Command::Pause).await.unwrap();
        let sent = wait_for_pushes(&notifier, 2).await;
        assert_eq!(sent[1].title, "afterhours paused");
        assert_eq!(sent.len(), 2);
    }
}
