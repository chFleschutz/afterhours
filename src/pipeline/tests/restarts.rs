//! What the next start finds after afterhours ended, by [`Handle::close`] or by a crash.

use super::*;
use crate::pipeline::job::MAX_FIX_CI;
use crate::state::{STOPPED_BY_OWNER, STOPPED_WITH_QUESTION};
use crate::store::GateRun;

/// #1 as an issue the driver had claimed.
fn claimed() -> Issue {
    Issue {
        assignees: vec![OWNER.to_owned()],
        ..issue(1)
    }
}

impl World {
    /// The run log forgets the issue once its run is over.
    async fn until_forgotten(&self) {
        let over = || self.store.running().unwrap().is_empty();
        self.eventually("the end in the run log", over).await;
        self.until("it to stop", |state| state.running.is_empty())
            .await;
    }

    /// The owner stopped #1, and afterhours ended before its run did.
    fn stop_noted(&self) {
        self.keep(|kept| {
            kept.items.push(crate::state::Item {
                issue: 1,
                title: "Issue 1".to_owned(),
                kind: ItemKind::Stopped,
                reason: STOPPED_BY_OWNER.to_owned(),
                question: None,
                since: 3,
            });
        });
    }

    /// The PR of M1's round (#50) as a draft, in GitHub.
    fn draft(&self) {
        self.github.edit_branch(ROUND, |branch| {
            branch.head = "r1".to_owned();
            branch.ahead = 1;
        });
        self.github.put_pr(PullRequest {
            draft: true,
            ..round_pr("r1")
        });
    }
}

// An issue in the middle of a step.

#[tokio::test]
async fn a_restart_goes_on_with_the_interrupted_step() {
    let mut world = World::new("restart-step", vec![claimed()]);
    world.on();
    world.step_on("feat/x", 1, Step::Implement, Some("s-old"), None);
    world.runs(1);
    world.does(1, "implement", |github| {
        implement(
            github,
            1,
            "on branch `feat/x` … Open the PR against `milestone/m1`",
        );
    });
    world.start().await;
    world.until_landed(1).await;
    let call = &world.calls()[0];
    assert_eq!(call.resume.as_deref(), Some("s-old"));
    assert_eq!(call.prompt, INTERRUPTED_PROMPT);
    assert_eq!(call.cwd, PathBuf::from("C:/w/feat-x"));
    let setup = (1, "feat/x".to_owned(), format!("origin/{ROUND}"));
    assert_eq!(world.workspace.calls()[0], setup, "the recorded branch");
    let steps = world.steps(1);
    assert_eq!(steps[0], (Step::Implement, 1, DONE), "the same row ends");
    assert_eq!(steps.len(), 3);
}

#[tokio::test]
async fn a_restart_reads_the_session_of_a_fix_from_its_transcript() {
    let data = tempfile::tempdir().unwrap();
    let mut world = World::new("restart-fix", vec![with_pr(1)]);
    world.config.data_dir = data.path().to_owned();
    let transcript = crate::transcript::path(data.path(), 1, "ci-1.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let line = r#"{"type":"system","subtype":"init","session_id":"s-fix"}"#;
    std::fs::write(&transcript, format!("{line}\n")).unwrap();
    world.github.edit_pr(101, |pr| pr.ci = CiStatus::Failure);
    world.on();
    world.cut_off(1, Step::Ci, None, None);
    world.start().await;
    world.until_landed(1).await;
    let calls = world.calls_for(1);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].resume.as_deref(), Some("s-fix"));
    assert_eq!(calls[0].prompt, INTERRUPTED_PROMPT);
    assert_eq!(world.steps(1), [(Step::Ci, 1, DONE), (Step::Ci, 2, DONE)]);
}

#[tokio::test]
async fn a_restart_gives_no_new_tries_to_fix_the_checks() {
    let mut world = World::new("restart-budget", vec![with_pr(1)]);
    world.github.edit_pr(101, |pr| pr.ci = CiStatus::Failure);
    world.on();
    for attempt in 1..=MAX_FIX_CI {
        world.step(1, Step::Ci, Some(&format!("fix-{attempt}")), DONE);
    }
    world.cut_off(1, Step::Ci, None, None);
    world.start().await;
    world.until_ended(1, Outcome::Failed).await;
    assert!(world.calls().is_empty());
    assert!(world.reasons()[0].contains("still red after 3 tries"));
}

#[tokio::test]
async fn a_restart_between_two_steps_goes_on_with_the_next() {
    for (log, step, session, next) in [
        (
            "restart-review",
            Step::Implement,
            Some("s"),
            "/afterhours:review 101",
        ),
        ("restart-checks", Step::Review, Some("s"), ""),
        ("restart-checks-again", Step::Ci, Some("s"), ""),
    ] {
        let mut world = World::new(log, vec![with_pr(1)]);
        world.on();
        world.cut_off(1, step, session, DONE);
        world.start().await;
        world.until_landed(1).await;
        let first = |call: &Call| call.prompt.lines().next().unwrap().to_owned();
        let prompts: Vec<_> = world.calls_for(1).iter().map(first).collect();
        assert_eq!(prompts.join(""), next, "{log}");
    }
}

#[tokio::test]
async fn a_restart_during_the_setup_begins_the_same_run_again() {
    let mut world = World::new("restart-setup", vec![issue(1)]);
    world.on();
    world.cut_off(1, Step::Implement, None, None);
    world.start().await;
    world.until_landed(1).await;
    let prompt = &world.calls()[0].prompt;
    assert!(prompt.contains(&format!("against `{ROUND}`")), "{prompt}");
    assert!(!prompt.contains(AGAIN_NOTE), "{prompt}");
    assert_eq!(world.steps(1).len(), 3, "in the same row");
}

#[tokio::test]
async fn a_restart_during_the_setup_keeps_the_session_of_an_answered_question() {
    let mut world = World::new("restart-answered", vec![issue(1)]);
    world.on();
    world.step(1, Step::Implement, Some("s1"), Some(Outcome::Stopped));
    world.cut_off(1, Step::Implement, None, None);
    world.start().await;
    world.until_landed(1).await;
    let call = &world.calls()[0];
    assert_eq!(call.resume.as_deref(), Some("s1"));
    assert_eq!(call.prompt, ANSWERED_PROMPT);
}

#[tokio::test]
async fn a_restart_before_a_handed_back_session_goes_on_still_reads_the_comments() {
    let mut world = World::new("restart-back", vec![with_pr(1)]);
    world.on();
    world.step(1, Step::Ci, Some("s-fix"), Some(Outcome::Killed));
    world.cut_off(1, Step::Ci, None, None);
    world.start().await;
    world.until_landed(1).await;
    let call = &world.calls()[0];
    assert_eq!(call.resume.as_deref(), Some("s-fix"));
    assert_eq!(call.prompt, STOPPED_PROMPT);
}

#[tokio::test]
async fn a_restart_during_a_later_wait_for_the_checks_is_no_hand_back() {
    let mut world = World::new("restart-second-wait", vec![with_pr(1)]);
    world.github.edit_pr(101, |pr| pr.ci = CiStatus::Failure);
    world.on();
    world.step(1, Step::Review, Some("s"), DONE);
    world.step(1, Step::Ci, Some("s-fix"), DONE);
    world.cut_off(1, Step::Ci, None, None);
    world.start().await;
    world.until_landed(1).await;
    assert_eq!(world.calls()[0].prompt, "/afterhours:fix-ci 101");
}

// An issue that was just ending.

#[tokio::test]
async fn a_question_asked_right_before_a_restart_is_a_question_not_a_failure() {
    let mut asked = issue(1);
    asked.labels = vec![NEEDS_DESIGN.to_owned()];
    let mut world = World::new("restart-asked", vec![asked]);
    world.on();
    world.cut_off(1, Step::Implement, Some("s1"), None);
    world.start().await;
    world.until_ended(1, Outcome::Stopped).await;
    world
        .until("the item", |state| !state.kept.items.is_empty())
        .await;
    assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
    assert!(world.assignees(1).is_empty(), "the answer is awaited");
    assert!(world.calls().is_empty());
    assert_eq!(world.state().kept.failures, 0);
}

#[tokio::test]
async fn an_end_that_was_not_reported_reaches_the_owner() {
    for (log, step, outcome, kind) in [
        (
            "end-failed",
            Step::Review,
            Outcome::Failed,
            ItemKind::Failed,
        ),
        (
            "end-asked",
            Step::Implement,
            Outcome::Stopped,
            ItemKind::Question,
        ),
    ] {
        let mut world = World::new(log, vec![issue(1)]);
        world.on();
        world.cut_off(1, step, Some("s"), Some(outcome));
        world.start().await;
        world
            .until("the item", |state| !state.kept.items.is_empty())
            .await;
        assert_eq!(world.state().kept.items[0].kind, kind);
        world.until_forgotten().await;
        world.nothing_more().await;
        assert!(world.calls().is_empty(), "it waits for the owner");
        let asked = kind == ItemKind::Question;
        assert_eq!(world.github.labels_added().len(), usize::from(asked));
        assert_eq!(world.assignees(1).is_empty(), asked);
    }
}

#[tokio::test]
async fn a_stop_that_was_not_finished_still_holds() {
    let mut free = with_pr(1);
    free.assignees.clear();
    for (log, issue, outcome) in [
        ("stop-cut-pr", free.clone(), None),
        ("stop-cut", issue(1), None),
        // Between two steps: the next look would have landed it.
        ("stop-cut-landing", free, DONE),
    ] {
        let mut world = World::new(log, vec![issue]);
        world.stop_noted();
        world.cut_off(1, Step::Ci, None, outcome);
        world.start().await;
        world.until_forgotten().await;
        world.nothing_more().await;
        assert_eq!(world.assignees(1), [OWNER], "{log}");
        assert_eq!(world.steps(1).last().unwrap().2, Some(Outcome::Killed));
        assert_eq!(world.merges(), [], "{log}: never landed");
        assert!(world.calls().is_empty(), "{log}: never started again");
        assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
    }
}

#[tokio::test]
async fn an_interrupted_issue_that_closed_meanwhile_is_over() {
    let mut closed = claimed();
    closed.open = false;
    let mut world = World::new("restart-closed", vec![closed, issue(2)]);
    world.on();
    world.cut_off(1, Step::Review, Some("s"), None);
    world.start().await;
    world.until_landed(2).await;
    assert_eq!(world.count(1, "review"), 0);
    assert_eq!(world.steps(1), [(Step::Review, 1, DONE)]);
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn an_issue_that_landed_right_before_the_end_is_not_done_again() {
    // Its PR merged, and afterhours ended before the run log knew.
    let mut world = World::new("restart-landed", vec![landed(1), blocked(2, 1)]);
    world.on();
    world.cut_off(1, Step::Ci, None, None);
    world.until_killed_at(2, "implement");
    world.start().await;
    world.until_session(2, "implement").await;
    assert_eq!(world.steps(1), [(Step::Ci, 1, DONE)]);
    assert_eq!(world.count(1, "review"), 0);
    assert_eq!(world.merges(), []);
}

// Several issues, and the owner's switches.

#[tokio::test]
async fn a_restart_goes_on_with_every_running_issue_before_anything_new() {
    let issues = vec![with_pr(1), with_pr(2), issue(3)];
    let mut world = World::new("restart-all", issues);
    world.on();
    for number in [1, 2] {
        world.cut_off(number, Step::Review, Some(&format!("s-{number}")), None);
        world.until_killed_at(number, "review");
    }
    world.until_killed_at(3, "implement");
    world.start().await;
    world
        .until("both to run", |state| state.runs(1) && state.runs(2))
        .await;
    world
        .eventually("a session", || !world.calls().is_empty())
        .await;
    world.nothing_more().await;
    // One place on the PC: the other one waits for it, and #3 is not begun.
    assert_eq!(world.calls().len(), 1);
    assert!(!world.state().runs(3));
    let first = whose(&world.calls()[0]).0;
    let second = 3 - first;
    world.act(Act::Stop { issue: first }).await;
    world.until_session(second, "review").await;
    let resumed = world.calls()[1].resume.clone();
    assert_eq!(resumed, Some(format!("s-{second}")));
}

#[tokio::test]
async fn an_interrupted_issue_finishes_though_its_milestone_is_off() {
    let mut world = World::new("restart-off", vec![with_pr(1), issue(2)]);
    world.keep(|kept| kept.entries[0].on = false);
    world.cut_off(1, Step::Review, Some("s"), None);
    world.start().await;
    world.until_session(1, "review").await;
    world.until_ended(1, Outcome::Done).await;
    world.nothing_more().await;
    assert_eq!(world.count(2, "implement"), 0);
}

#[tokio::test]
async fn an_issue_let_land_while_its_milestone_is_off_lands_after_a_restart() {
    let mut world = World::new("restart-land-off", vec![with_pr(1)]);
    world.keep(|kept| {
        kept.run_state = RunState::Idle;
        kept.entries[0].on = false;
    });
    world.went_through(1);
    // Somebody else commented on it, so it waits for the owner.
    world.github.edit_pr(101, |pr| {
        pr.comment_authors.push("alice".to_owned());
        pr.ci = CiStatus::Pending;
    });
    world.github.run_checks(None);
    world.start().await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    world.act(Act::LandAnyway { issue: 1 }).await;
    let waits_again = || world.steps(1).len() == 4;
    world.eventually("its checks step", waits_again).await;
    world.driver().close().await;
    world.github.edit_pr(101, |pr| pr.ci = CiStatus::Success);
    world.start().await;
    world.until_landed(1).await;
    assert_eq!(world.merges(), [(101, "h1".to_owned())]);
    assert_eq!(world.reasons(), Vec::<String>::new());
    assert_eq!(world.state().kept.run_state, RunState::Idle);
}

#[tokio::test]
async fn an_issue_waits_for_a_project_folder_that_is_gone() {
    let mut world = World::new("restart-gone", vec![issue(1), issue(2)]);
    world.on();
    world.cut_off(1, Step::Implement, None, None);
    world.workspace.set_gone(true);
    world.start().await;
    let waits = |state: &DriverState| {
        let mut running = state.running.iter();
        running.any(|on| on.now.as_deref() == Some("Waits for the project's folder"))
    };
    world.until("it to wait for the folder", waits).await;
    world.nothing_more().await;
    assert_eq!(world.reasons(), Vec::<String>::new());
    assert_eq!(world.state().kept.failures, 0);
    assert_eq!(world.workspace.calls(), [], "nothing is tried meanwhile");

    world.act(Act::Stop { issue: 1 }).await;
    world.until_ended(1, Outcome::Killed).await;
    world
        .act(Act::Continue {
            issue: 1,
            text: None,
        })
        .await;
    world.nothing_more().await;
    assert_eq!(world.workspace.calls(), [], "nor does it start again");
    world.workspace.set_gone(false);
    world.until_landed(1).await;
}

#[tokio::test]
async fn a_pause_lasts_over_a_restart() {
    let mut world = World::new("restart-paused", vec![with_pr(1)]);
    world.keep(|kept| kept.run_state = RunState::Paused);
    world.cut_off(1, Step::Review, Some("s-review"), None);
    world.start().await;
    world.nothing_more().await;
    assert!(world.calls().is_empty());
    assert_eq!(world.state().to_resume, [1]);
    world.act(Act::ResumeProject).await;
    world.until_landed(1).await;
    assert_eq!(world.calls()[0].resume.as_deref(), Some("s-review"));
}

#[tokio::test]
async fn a_pause_right_after_a_start_lets_what_ran_before_finish() {
    let mut world = World::new("restart-then-pause", vec![with_pr(1), issue(2)]);
    world.github.slow_reads(Duration::from_millis(50));
    world.on();
    world.cut_off(1, Step::Review, Some("s-review"), None);
    world.start().await;
    world.act(Act::PauseProject).await;
    assert_eq!(world.state().kept.run_state, RunState::Pausing);
    world
        .until("the pause", |state| {
            state.kept.run_state == RunState::Paused
        })
        .await;
    world.nothing_more().await;
    assert_eq!(world.count(1, "review"), 1);
    assert_eq!(world.count(2, "implement"), 0);
}

#[tokio::test]
async fn what_the_owner_stops_now_goes_on_only_when_they_resume_it() {
    // As the app does it: close, pause, open again.
    let mut world = closed_during("stop-now", "review").await;
    world.log().pause().unwrap();
    world.start().await;
    assert_eq!(world.state().kept.run_state, RunState::Paused);
    world.nothing_more().await;
    assert_eq!(world.count(1, "review"), 1);
    world.act(Act::ResumeProject).await;
    world.until_landed(1).await;
    let on = &world.calls_of(1, "review")[1];
    assert_eq!(on.resume, None, "it had not said its id yet");
    assert_eq!(world.steps(1).len(), 3);
}

#[tokio::test]
async fn a_pause_waits_for_every_interrupted_issue() {
    let mut asked = issue(1);
    asked.labels = vec![NEEDS_DESIGN.to_owned()];
    let mut world = World::new("restart-pausing", vec![asked, with_pr(2)]);
    world.keep(|kept| kept.run_state = RunState::Pausing);
    // #1 had just asked; #2 was in its review.
    world.cut_off(1, Step::Implement, Some("s1"), None);
    world.cut_off(2, Step::Review, Some("s2"), None);
    world.start().await;
    world
        .until("the pause", |state| {
            state.kept.run_state == RunState::Paused
        })
        .await;
    assert_eq!(world.count(2, "review"), 1);
    assert_eq!(world.steps(1).last().unwrap().2, Some(Outcome::Stopped));
}

#[tokio::test]
async fn a_pause_whose_issues_had_all_ended_is_a_pause() {
    let mut world = World::new("restart-pause-over", vec![landed(1)]);
    world.keep(|kept| kept.run_state = RunState::Pausing);
    world.went_through(1);
    world.start().await;
    assert_eq!(world.state().kept.run_state, RunState::Paused);
}

#[tokio::test]
async fn nothing_is_talked_to_before_a_restart_went_on_with_it() {
    let mut world = World::new("restart-talk", vec![with_pr(1)]);
    world.keep(|kept| kept.run_state = RunState::Paused);
    world.cut_off(1, Step::Review, Some("s"), None);
    world.start().await;
    let why = world.refuses(say_to(1, "hi")).await;
    assert!(why.contains("goes on by itself"), "{why}");
    assert!(!world.is_busy(1));
}

#[tokio::test]
async fn an_order_the_run_log_lost_a_step_of_starts_from_the_run_log() {
    // The owner's words were stored, GitHub took the issue back, and afterhours ended before
    // the item went: the issue is taken as it is on GitHub.
    let mut world = World::new("restart-half-answer", vec![issue(1)]);
    world.keep(|kept| {
        kept.items.push(crate::state::Item {
            issue: 1,
            title: "Issue 1".to_owned(),
            kind: ItemKind::Question,
            reason: STOPPED_WITH_QUESTION.to_owned(),
            question: Some("Which one?".to_owned()),
            since: 3,
        });
    });
    world.step(1, Step::Implement, Some("s1"), Some(Outcome::Stopped));
    world.log().add_message(1, "Blue").unwrap();
    world.start().await;
    world.until_landed(1).await;
    let call = &world.calls()[0];
    assert_eq!(call.resume.as_deref(), Some("s1"));
    assert!(call.prompt.ends_with("Blue"));
    assert!(world.reasons().is_empty());
}

// The own work of a milestone.

#[tokio::test]
async fn a_pr_that_was_made_but_not_noted_is_found() {
    let mut world = World::new("own-unnoted", vec![landed(1)]);
    world.on();
    world.went_through(1);
    world.draft();
    world.start().await;
    world.until_ready().await;
    assert_eq!(world.round().pr, Some(50));
    let made = world.wrote(|write| matches!(write, Write::CreatePr { .. }));
    assert_eq!(made, 0, "no second one");
    assert_eq!(world.count(50, "finish"), 1);
}

#[tokio::test]
async fn the_last_session_goes_on_after_a_restart() {
    let mut world = World::new("own-session-cut", vec![landed(1)]);
    world.keep(|kept| kept.rounds[0].pr = Some(50));
    world.went_through(1);
    world.draft();
    world.cut_off(50, Step::Finish, Some("s-finish"), None);
    world.start().await;
    world.until_ready().await;
    let calls = world.calls_of(50, "finish");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].resume.as_deref(), Some("s-finish"));
    assert_eq!(calls[0].prompt, INTERRUPTED_PROMPT);
    assert!(!world.github.pr(50).draft);
}

#[tokio::test]
async fn a_draft_whose_last_session_was_done_gets_ready_without_another() {
    // Afterhours ended after the session: in the step's end, before or after the PR was ready.
    for (log, draft) in [("own-draft", true), ("own-no-draft", false)] {
        let mut world = World::new(log, vec![landed(1)]);
        world.keep(|kept| kept.rounds[0].pr = Some(50));
        world.went_through(1);
        world.draft();
        world.github.edit_pr(50, |pr| pr.draft = draft);
        world.cut_off(50, Step::Finish, Some("s-finish"), DONE);
        world.start().await;
        world.until_ready().await;
        assert!(world.calls().is_empty(), "{log}");
        let pr = world.github.pr(50);
        assert!(!pr.draft && pr.body.contains("Closes #1"), "{}", pr.body);
        assert_eq!(world.round().finished_head.as_deref(), Some("r1"));
    }
}

#[tokio::test]
async fn a_partial_draft_whose_last_session_was_done_stays_one_after_a_restart() {
    let mut parked = issue(3);
    parked.labels = vec![NEEDS_DESIGN.to_owned()];
    let mut world = World::new("own-partial-cut", vec![landed(1), parked]);
    world.keep(|kept| kept.rounds[0].pr = Some(50));
    world.went_through(1);
    world.draft();
    world.cut_off(50, Step::Finish, Some("s-finish"), DONE);
    world.start().await;
    world.until_partial().await;
    assert!(world.calls().is_empty());
    assert!(world.github.pr(50).draft);
    // No wait for the checks is in the run log: it would look as if they had passed.
    assert_eq!(world.steps(50), [(Step::Finish, 1, DONE)]);
    // It waits over the next restart too.
    world.restart().await;
    world.nothing_more().await;
    assert!(world.calls().is_empty());
    assert_eq!(
        world.turns(),
        [(Subject::Milestone("M1".to_owned()), TurnKind::Look)]
    );
}

#[tokio::test]
async fn green_checks_that_were_not_noted_are_looked_at_again() {
    for (log, outcome) in [("own-ci-cut", None), ("own-ci-green", DONE)] {
        let mut world = World::new(log, vec![landed(1)]);
        world.round_is_ready();
        world.keep(|kept| kept.rounds[0].pr = Some(50));
        world.cut_off(50, Step::Ci, None, outcome);
        world.start().await;
        world.until_ready().await;
        assert!(world.calls().is_empty(), "{log}");
        assert_eq!(world.round().finished_head.as_deref(), Some("r1"));
    }
}

#[tokio::test]
async fn a_merge_that_was_not_noted_ends_the_round_at_the_next_start() {
    let mut world = World::new("own-merged-off", vec![landed(1)]);
    world.round_is_ready();
    world.github.merged(50);
    world.start().await;
    world
        .until("the round to be tidied up", |state| {
            state.kept.rounds[0].tidied
        })
        .await;
    assert!(!world.state().kept.is_on(&m1()));
    assert_eq!(world.github.branch(ROUND), None);
}

#[tokio::test]
async fn what_is_left_of_a_round_goes_also_when_the_first_try_was_cut_off() {
    let mut world = World::new("own-tidy-cut", vec![landed(1)]);
    world.round_is_ready();
    world.keep(|kept| {
        kept.run_state = RunState::Idle;
        kept.entries[0].on = false;
        kept.rounds[0].pr = Some(50);
        kept.rounds[0].merged_at = Some(9);
    });
    // The round's branch is gone already, the issue's is not.
    world.github.merged(50);
    world.github.branch_deleted(ROUND);
    world.github.add_branch(&branch_of(1), "h1");
    world.start().await;
    world
        .until("the round to be tidied up", |state| {
            state.kept.rounds[0].tidied
        })
        .await;
    assert_eq!(world.github.branch(&branch_of(1)), None);
}

// close(), then start again.

/// Closes the driver while #1 is at `step`, and starts it again.
async fn closed_during(log: &str, step: &str) -> World {
    let mut world = World::new(log, vec![issue(1)]);
    world.until_killed_at(1, step);
    world.run().await;
    world.until_session(1, step).await;
    world.driver().close().await;
    assert_eq!(world.steps(1).last().unwrap().2, None, "as a crash would");
    assert_eq!(world.store.running().unwrap().len(), 1);
    world
}

#[tokio::test]
async fn a_closed_project_goes_on_with_the_session_it_was_in() {
    for step in ["implement", "review"] {
        let mut world = closed_during(&format!("close-{step}"), step).await;
        let kept = world.state().kept;
        world.start().await;
        world.until_landed(1).await;
        assert_eq!(kept.run_state, RunState::Running);
        assert_eq!(world.count(1, step), 2);
        assert_eq!(world.steps(1).len(), 3, "in the same steps");
        assert!(world.reasons().is_empty());
        assert_eq!(world.state().kept.failures, 0);
    }
}

#[tokio::test]
async fn a_closed_project_takes_no_more_orders_and_does_nothing() {
    let world = closed_during("close-over", "implement").await;
    let writes = world.github.writes().len();
    let refused = world.driver().act(run_m1()).await.unwrap_err();
    assert_eq!(refused.kind, ActErrorKind::Closed);
    // Again is fine.
    world.driver().close().await;
    world.github.edit(1, |issue| issue.assignees.clear());
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 1);
    assert_eq!(world.github.writes().len(), writes);
}

#[tokio::test]
async fn a_project_closed_during_a_setup_the_checks_or_a_landing_goes_on() {
    // The setup.
    let mut world = World::new("close-setup", vec![issue(1)]);
    world.workspace.never_ready();
    world.run().await;
    world
        .eventually("the setup", || !world.workspace.calls().is_empty())
        .await;
    world.restart().await;
    world.until_landed(1).await;
    assert_eq!(world.steps(1).len(), 3);

    // The checks.
    let mut world = World::new("close-ci", vec![issue(1)]);
    world.github.run_checks(None);
    world.run().await;
    world.until_ci(1).await;
    world.driver().close().await;
    world.github.run_checks(Some(CiStatus::Success));
    world.start().await;
    world.until_landed(1).await;
    assert_eq!(world.steps(1).len(), 3);
    assert_eq!(world.calls_for(1).len(), 2);

    // The landing, which waits for GitHub.
    let mut world = World::new("close-landing", vec![with_pr(1)]);
    world.on();
    world.cut_off(1, Step::Review, Some("s"), DONE);
    world.github.slow_reads(Duration::from_millis(40));
    world.start().await;
    world.until_ci(1).await;
    world
        .until("the checks to pass", |state| {
            let steps = state.steps.get(&1).unwrap();
            steps.last().unwrap().step == Step::Ci || !state.runs(1)
        })
        .await;
    world.restart().await;
    world.until_landed(1).await;
    assert_eq!(world.merges().len(), 1, "once");
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn a_project_closed_during_a_milestones_own_work_goes_on() {
    for step in ["finish", "ci"] {
        let mut world = World::new(&format!("close-own-{step}"), vec![landed(1)]);
        world.on();
        world.went_through(1);
        world.draft();
        if step == "ci" {
            world.github.edit_pr(50, |pr| pr.ci = CiStatus::Failure);
        }
        world.until_killed_at(50, step);
        world.start().await;
        world.until_session(50, step).await;
        world.restart().await;
        world.until_ready().await;
        assert_eq!(world.count(50, step), 2);
        assert_eq!(
            world.count(50, "finish"),
            if step == "finish" { 2 } else { 1 }
        );
        assert!(world.reasons().is_empty());
    }
}

#[tokio::test]
async fn a_talk_ends_with_the_project_and_the_issue_waits_as_before() {
    let mut world = World::new("close-talk", vec![issue(1)]);
    world.asks(1);
    world.run().await;
    world.until_ended(1, Outcome::Stopped).await;
    world.until_killed_at(1, "talk");
    world.act(say_to(1, "Why?")).await;
    world.until_session(1, "talk").await;
    world.restart().await;
    assert!(world.state().talks.is_empty());
    assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
    world.act(go_on(1)).await;
    world.until_landed(1).await;
    // The session knows of the talk.
    let on = &world.calls_of(1, "implement")[1];
    assert_eq!(on.prompt, TALKED_PROMPT);
}

#[tokio::test]
async fn a_restart_during_the_gate_runs_it_again() {
    let mut world = World::new("restart-gate", vec![landed(1)]).gated();
    world.round_is_ready();
    world.keep(|kept| {
        kept.rounds[0].pr = Some(50);
        kept.rounds[0].changes_asked = true;
    });
    world.workspace.gate_never_ends();
    world.start().await;
    world.until_gates(1).await;
    world.restart().await;
    world.until_ready().await;
    let runs = world.workspace.gates();
    let runs: Vec<u32> = runs.iter().map(|gate| gate.attempt).collect();
    assert_eq!(runs, [1, 1], "the same step went on");
    let gate = (Step::Gate, 1, DONE);
    assert!(world.steps(50).contains(&gate), "{:?}", world.steps(50));
    assert_eq!(world.count(50, "finish"), 1);
}

#[tokio::test]
async fn the_session_that_fixes_the_gate_goes_on_after_a_restart() {
    let mut world = World::new("restart-gate-fix", vec![landed(1)]).gated();
    world.round_is_ready();
    world.keep(|kept| kept.rounds[0].pr = Some(50));
    world.github.edit_pr(50, |pr| pr.draft = true);
    world.step(50, Step::Finish, Some("s-finish"), DONE);
    world.cut_off(50, Step::Gate, Some("s-gate"), None);
    let row = world.log().steps_for_issue(50).unwrap().pop().unwrap().id;
    let failed = GateRun {
        command: "ctest".to_owned(),
        head: "r1".to_owned(),
        took: Some(60),
        exit_code: Some(2),
    };
    world.log().set_gate(row, &failed).unwrap();
    world.start().await;
    world.until_ready().await;
    let call = &world.calls_of(50, "gate")[0];
    assert_eq!(call.resume.as_deref(), Some("s-gate"));
    assert_eq!(call.contract, None, "it may end at any time");
    assert_eq!(world.gate_heads(), ["r1+fix"], "only what it pushed");
    assert!(!world.github.pr(50).draft);
}

#[tokio::test]
async fn a_window_with_a_session_stays_when_the_project_closes() {
    let mut world = World::new("close-terminal", vec![issue(1)]);
    world.asks(1);
    world.run().await;
    world.until_ended(1, Outcome::Stopped).await;
    world.act(Act::OpenTerminal { issue: 1 }).await;
    world
        .eventually("the window", || !world.runner.terminals().is_empty())
        .await;
    let closed = tokio::time::timeout(Duration::from_secs(5), world.driver().close());
    assert!(closed.await.is_ok(), "it does not wait for the window");
}

#[tokio::test]
async fn an_order_under_way_is_done_before_the_project_closes() {
    let mut world = World::new("close-merge", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.github.slow_reads(Duration::from_millis(80));
    let driver = world.driver().clone();
    let merge = tokio::spawn(async move { driver.act(merge_at(50, "r1")).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    world.driver().close().await;
    assert_eq!(merge.await.unwrap(), Ok(()));
    assert_eq!(world.merges().len(), 1);
    let round = world.store.load().unwrap().rounds.pop().unwrap();
    assert!(round.merged_at.is_some(), "and the run log knows");
}

#[tokio::test]
async fn a_project_opens_with_what_it_knew() {
    let mut world = World::new("close-knows", vec![landed(1)]);
    world.round_is_ready();
    world.github.go_offline(true);
    world.start().await;
    let state = world.state();
    assert!(state.kept.is_on(&m1()));
    assert_eq!(state.steps[&1].len(), 3);
    assert_eq!(state.kept.rounds[0].pr, Some(50));
    world
        .until("the reason", |state| state.read_error.is_some())
        .await;
    world.nothing_more().await;
    assert!(world.github.writes().is_empty());
}

#[tokio::test]
async fn nothing_goes_on_once_nobody_has_a_handle() {
    let mut world = World::new("close-dropped", vec![issue(1)]);
    world.until_killed_at(1, "implement");
    world.run().await;
    world.until_session(1, "implement").await;
    world.driver = None;
    // Only the test itself still has GitHub: no task reads or writes it.
    let ended = || Arc::strong_count(&world.github) == 2;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ended() {
        assert!(Instant::now() < deadline, "a task goes on");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(world.steps(1), [(Step::Implement, 1, None)]);
}
