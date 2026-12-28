//! One issue's way from its worktree to its milestone's branch.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::github::MergeState;
use crate::pipeline::job::MAX_FIX_CI;
use crate::pipeline::run::{HUNG, MAX_FETCHES, NO_PR, is_fetch};
use crate::state::{PAUSED_AFTER_FAILURES, STOPPED_BY_OWNER, STOPPED_WITH_QUESTION};
use crate::worktree::Workspace;

#[tokio::test]
async fn an_issue_goes_through_its_steps_and_lands_in_its_milestones_branch() {
    let mut world = World::new("issue-lands", vec![issue(1), issue(2)]);
    world.until_killed_at(2, "implement");
    world.run().await;
    world.until_landed(1).await;
    world.until_session(2, "implement").await;
    let steps = [
        (Step::Implement, 1, DONE),
        (Step::Review, 1, DONE),
        (Step::Ci, 1, DONE),
    ];
    assert_eq!(world.steps(1), steps);
    let prompts = world.prompts();
    assert_eq!(
        prompts[..2],
        ["/afterhours:implement 1 auto", "/afterhours:review 101"]
    );
    let implement = &world.calls()[0];
    let says = "from `origin/milestone/m1`. Open the PR against `milestone/m1`.";
    assert!(implement.prompt.contains(says), "{}", implement.prompt);
    assert_eq!(
        implement.default_branch, "main",
        "no session may push to it"
    );
    assert_eq!(implement.transcript, transcript(1, "implement-1.jsonl"));
    // The merge names the head commit the driver looked at.
    assert_eq!(world.merges(), [(101, "h1".to_owned())]);
    assert!(
        world.github.issue(1).open,
        "it closes with the milestone's PR"
    );
    assert_eq!(world.assignees(1), [OWNER]);
    assert_eq!(world.reasons(), [""; 0]);
}

#[tokio::test]
async fn the_state_shows_the_step_its_transcript_and_what_the_session_does() {
    let mut world = World::new("issue-shows", vec![issue(1)]);
    world.github.run_checks(None);
    world.say(1, "review", Script::UntilTold(completed("s-review")));
    world.run().await;
    let on = |state: &DriverState| state.running.first().cloned();
    let doing = "Edit forces.cppm";
    world
        .until("the session's last tool call", |state| {
            on(state).is_some_and(|on| on.step == Step::Review && on.now.as_deref() == Some(doing))
        })
        .await;
    let running = on(&world.state()).unwrap();
    assert_eq!(running.transcript.as_deref(), Some("review-1.jsonl"));
    assert_eq!(
        (running.issue, running.entry, running.own),
        (1, m1(), false)
    );
    assert!(running.since > 0);

    world.act(say_to(1, "go on")).await;
    world.until_ci(1).await;
    let running = on(&world.state()).unwrap();
    assert_eq!(running.transcript, None, "no session runs while CI does");
    assert_eq!(running.now.as_deref(), Some("Waits for CI"));
    world.github.run_checks(Some(CiStatus::Success));
    world.until_landed(1).await;
}

#[tokio::test]
async fn a_question_stops_the_issue_and_the_driver_adds_needs_design() {
    let mut world = World::new("issue-asks", vec![issue(1)]);
    world.asks(1);
    world.run().await;
    world.until_ended(1, Outcome::Stopped).await;
    let labelled = [(1, NEEDS_DESIGN.to_owned())];
    assert_eq!(world.github.labels_added(), labelled);
    assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
    let question = world.state().kept.items[0].question.clone();
    assert_eq!(question.as_deref(), Some("Which one?"));
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 1, "no review, and not taken again");
    assert_eq!(world.state().kept.failures, 0, "a question is no failure");
}

#[tokio::test]
async fn a_session_that_added_needs_design_itself_gets_no_second_label() {
    let mut world = World::new("issue-asks-labelled", vec![issue(1)]);
    world.does(1, "implement", |github| {
        ask(github, 1);
        github.edit(1, |issue| issue.labels.push(NEEDS_DESIGN.to_owned()));
    });
    world.run().await;
    world.until_ended(1, Outcome::Stopped).await;
    assert!(world.github.labels_added().is_empty());
}

#[tokio::test]
async fn a_session_that_asks_after_it_opened_a_pr_is_through() {
    let mut world = World::new("issue-pr-counts", vec![issue(1)]);
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `milestone/m1`");
        ask(github, 1);
    });
    world.run().await;
    world.until_landed(1).await;
}

#[tokio::test]
async fn an_implement_session_without_a_pr_or_a_question_fails() {
    let mut world = World::new("issue-no-pr", vec![issue(1)]);
    world.gives_up(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.reasons(), [NO_PR]);
    let kept = world.state().kept;
    assert_eq!((kept.failures, kept.run_state), (1, RunState::Running));
    world.nothing_more().await;
    let calls = world.calls();
    assert_eq!(calls.len(), 2, "it goes on once, and is not taken again");
    assert_eq!(calls[1].resume.as_deref(), Some("implement-1"));
    assert_eq!(calls[1].transcript, calls[0].transcript);
    let facts = "The branch `issue/1-issue-1` has no commit that `origin/milestone/m1` lacks.";
    assert!(calls[1].prompt.contains(facts), "{}", calls[1].prompt);
    let failed = Some(Outcome::Failed);
    assert_eq!(world.steps(1), [(Step::Implement, 1, failed)], "one step");
    assert_eq!(world.assignees(1), [OWNER], "else it would start again");
    let comments = world.comments(1);
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(comments[0].contains(NO_PR), "{}", comments[0]);
    assert!(world.opened().is_empty() && world.workspace.pushes().is_empty());
}

#[tokio::test]
async fn a_session_that_hung_on_its_own_command_goes_on_once_then_says_so() {
    let mut world = World::new("issue-hung", vec![issue(1)]);
    world.hangs(1);
    world.hangs(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.reasons(), [HUNG]);
    let calls = world.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].resume.as_deref(), Some("s-hung"));
    let why = "a command it had started still ran";
    assert!(calls[1].prompt.contains(why), "{}", calls[1].prompt);
    let comments = world.comments(1);
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(comments[0].contains(HUNG), "{}", comments[0]);
    assert_eq!(world.state().kept.failures, 1);
}

#[tokio::test]
async fn the_reason_of_a_failure_is_that_of_the_last_turn() {
    let mut world = World::new("issue-hung-first", vec![issue(1)]);
    world.hangs(1);
    world.leaves(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.reasons(), [NO_PR]);
}

#[tokio::test]
async fn commits_without_a_pr_get_one_from_the_driver_and_are_reviewed() {
    let mut world = World::new("issue-left-pr", vec![issue(1)]);
    world.leaves(1);
    world.workspace.commit(&branch_of(1));
    world.run().await;
    world.until_landed(1).await;
    let opened = world.opened();
    assert_eq!(opened.len(), 1);
    let pr = &opened[0];
    assert_eq!((&*pr.head, &*pr.base), (&*branch_of(1), ROUND));
    assert_eq!((&*pr.title, pr.draft), ("Issue 1", false));
    assert!(pr.body.contains("Closes #1") && pr.body.contains("> ok"));
    assert_eq!(world.workspace.pushes(), [branch_of(1)]);
    let steps = [Step::Implement, Step::Review, Step::Ci].map(|step| (step, 1, DONE));
    assert_eq!(world.steps(1), steps);
    assert_eq!(world.count(1, "implement"), 1, "no session has to go on");
    assert_eq!(world.state().kept.failures, 0);
    assert!(world.reasons().is_empty() && world.comments(1).is_empty());
}

#[tokio::test]
async fn uncommitted_changes_go_back_to_the_session_and_into_no_pr() {
    let mut world = World::new("issue-left-dirty", vec![issue(1)]);
    world.workspace = Arc::new(FakeWorkspace::new("C:/w").dirty(&branch_of(1)));
    world.workspace.commit(&branch_of(1));
    world.gives_up(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    let prompt = &world.calls()[1].prompt;
    for fact in ["has 1 commit that", "has changes that are not committed"] {
        assert!(prompt.contains(fact), "{prompt}");
    }
    assert!(world.opened().is_empty() && world.workspace.pushes().is_empty());
}

#[tokio::test]
async fn commits_of_a_session_that_was_cut_off_get_no_pr_from_the_driver() {
    let mut world = World::new("issue-left-cut", vec![issue(1)]);
    world.workspace.commit(&branch_of(1));
    world.hangs(1);
    world.leaves(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.count(1, "implement"), 2);
    assert!(world.opened().is_empty() && world.workspace.pushes().is_empty());
}

#[tokio::test]
async fn a_session_that_opens_its_pr_when_it_goes_on_did_not_fail() {
    let mut world = World::new("issue-second-turn", vec![issue(1)]);
    world.hangs(1);
    world.run().await;
    world.until_landed(1).await;
    assert_eq!(world.count(1, "implement"), 2);
    assert_eq!(world.state().kept.failures, 0);
    assert!(world.reasons().is_empty() && world.comments(1).is_empty());
}

#[tokio::test]
async fn a_session_may_still_ask_when_it_goes_on() {
    let mut world = World::new("issue-second-asks", vec![issue(1)]);
    world.leaves(1);
    world.asks(1);
    world.run().await;
    world.until_ended(1, Outcome::Stopped).await;
    assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
    assert!(world.comments(1).is_empty(), "a question is no failure");
}

#[tokio::test]
async fn a_session_that_broke_or_ran_out_of_time_does_not_go_on() {
    let late = || ends("s", End::TimedOut);
    let broke = || failed(Some("s"), "boom");
    for (log, first, second) in [
        ("issue-late", Some(late()), None),
        ("issue-broke", Some(broke()), None),
        ("issue-then-late", None, Some(late())),
        ("issue-then-broke", None, Some(broke())),
    ] {
        let mut world = World::new(log, vec![issue(1)]);
        world.workspace.commit(&branch_of(1));
        let turns = if first.is_some() { 1 } else { 2 };
        if first.is_none() {
            world.hangs(1);
        }
        let end = first.or(second).unwrap();
        world.say(1, "implement", Script::Outcome(end));
        world.run().await;
        world.until_ended(1, Outcome::Failed).await;
        world.nothing_more().await;
        assert_eq!(world.count(1, "implement"), turns, "{log}");
        assert!(world.opened().is_empty(), "{log}");
        assert!(world.comments(1).is_empty(), "{log}: only for no PR");
        assert_eq!(world.state().kept.failures, 1, "{log}");
    }
}

#[tokio::test]
async fn a_stop_while_the_session_goes_on_is_a_stop() {
    let mut world = World::new("issue-second-stop", vec![issue(1)]);
    world.leaves(1);
    world.until_killed_at(1, "implement");
    world.run().await;
    world.until_sessions(1, "implement", 2).await;
    world.act(Act::Stop { issue: 1 }).await;
    world.until_ended(1, Outcome::Killed).await;
    assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
    assert!(world.comments(1).is_empty());
}

#[tokio::test]
async fn a_stop_while_github_is_read_after_the_session_is_a_stop() {
    for turns in [1, 2] {
        let mut world = World::new(&format!("issue-read-stop-{turns}"), vec![issue(1)]);
        if turns == 2 {
            world.leaves(1);
        }
        let over = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&over);
        world.does(1, "implement", move |github| {
            github.slow_reads(Duration::from_millis(300));
            ended.store(true, Ordering::SeqCst);
        });
        world.run().await;
        let is_over = || over.load(Ordering::SeqCst);
        world.eventually("the end of the session", is_over).await;
        world.act(Act::Stop { issue: 1 }).await;
        world.until_ended(1, Outcome::Killed).await;
        world.nothing_more().await;
        assert_eq!(world.count(1, "implement"), turns);
        assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
        assert!(world.comments(1).is_empty(), "turn {turns}");
        let steps = world.log().steps_for_issue(1).unwrap();
        assert_eq!(steps.last().unwrap().outcome, Some(Outcome::Killed));
    }
}

#[tokio::test]
async fn a_session_whose_worktree_is_gone_does_not_go_on() {
    let mut world = World::new("issue-second-gone", vec![issue(1)]);
    let runner = Arc::clone(&world.runner);
    world.does(1, "implement", move |_| runner.lose_worktrees());
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.count(1, "implement"), 1);
    let comments = world.comments(1);
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("the session cannot go on"));
}

#[tokio::test]
async fn a_push_waits_while_github_is_away_and_a_pr_whose_answer_got_lost_is_found() {
    let mut world = World::new("issue-left-offline", vec![issue(1)]);
    let mut workspace = FakeWorkspace::new("C:/w");
    let github = Arc::clone(&world.github);
    workspace.at_push = Some(Box::new(move |push| {
        if push > 1 {
            github.lose_connection();
            return Ok(());
        }
        github.go_offline(true);
        anyhow::bail!("`git push` failed: Could not resolve host")
    }));
    workspace.commit(&branch_of(1));
    world.workspace = Arc::new(workspace);
    world.leaves(1);
    world.run().await;
    let waits = |state: &DriverState| {
        let on = state.running.first();
        on.is_some_and(|on| on.now.as_deref() == Some("Waits for GitHub"))
    };
    let pushed = || !world.workspace.pushes().is_empty();
    world.eventually("the first push", pushed).await;
    world.until("it to wait", waits).await;
    assert!(world.opened().is_empty());
    // The next push that gets through loses the answer to the new PR.
    world.github.go_offline(false);
    let opened = || !world.opened().is_empty();
    world.eventually("the PR", opened).await;
    world.nothing_more().await;
    world.github.go_offline(false);
    world.until_landed(1).await;
    assert_eq!(world.opened().len(), 1, "not opened twice");
    assert_eq!(world.state().kept.failures, 0);
}

#[tokio::test]
async fn an_issue_that_closes_before_the_driver_opens_its_pr_gets_none() {
    let mut world = World::new("issue-left-closed", vec![issue(1)]);
    let mut workspace = FakeWorkspace::new("C:/w");
    let github = Arc::clone(&world.github);
    workspace.at_push = Some(Box::new(move |_| {
        github.edit(1, |issue| issue.open = false);
        Ok(())
    }));
    workspace.commit(&branch_of(1));
    world.workspace = Arc::new(workspace);
    world.leaves(1);
    world.run().await;
    world.until_ended(1, Outcome::Done).await;
    assert!(world.opened().is_empty());
    // Its worktree is kept, which the driver says a little later.
    let mut reasons = world.reasons().into_iter();
    assert!(reasons.all(|reason| reason == "Its branch has commits"));
}

#[tokio::test]
async fn a_pr_that_was_closed_while_its_session_ran_is_not_opened_again() {
    let mut world = World::new("issue-left-pr-closed", vec![issue(1)]);
    world.workspace.commit(&branch_of(1));
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `milestone/m1`");
        github.edit_pr(101, |pr| pr.state = PrState::Closed);
    });
    world.leaves(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert!(world.opened().is_empty() && world.workspace.pushes().is_empty());
    let calls = world.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].prompt.contains("- PR #101 from it was closed"));
}

#[tokio::test]
async fn a_pr_of_the_drivers_that_is_closed_before_its_answer_came_is_not_opened_again() {
    let mut world = World::new("issue-left-lost-closed", vec![issue(1)]);
    let mut workspace = FakeWorkspace::new("C:/w");
    let github = Arc::clone(&world.github);
    workspace.at_push = Some(Box::new(move |_| {
        github.lose_connection();
        Ok(())
    }));
    workspace.commit(&branch_of(1));
    world.workspace = Arc::new(workspace);
    world.leaves(1);
    world.run().await;
    let number = || {
        let pr = |write| match write {
            Write::CreatePr { number, pr } if pr.head == branch_of(1) => Some(number),
            _ => None,
        };
        world.github.writes().into_iter().find_map(pr)
    };
    world.eventually("the PR", || number().is_some()).await;
    let pr = number().unwrap();
    world.github.edit_pr(pr, |pr| pr.state = PrState::Closed);
    world.github.go_offline(false);
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.opened().len(), 1);
    let reasons = world.reasons();
    let why = format!("PR #{pr} from its branch was closed meanwhile");
    assert!(reasons[0].ends_with(&why), "{reasons:?}");
}

#[tokio::test]
async fn a_pr_that_was_merged_while_its_session_ran_is_all_there_was_to_do() {
    let mut world = World::new("issue-left-pr-merged", vec![issue(1)]);
    world.workspace.commit(&branch_of(1));
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `milestone/m1`");
        github.merged(101);
    });
    world.run().await;
    world.until_ended(1, Outcome::Done).await;
    world.nothing_more().await;
    assert_eq!(world.count(1, "implement"), 1);
    assert!(world.opened().is_empty() && world.workspace.pushes().is_empty());
    assert!(world.reasons().is_empty() && world.comments(1).is_empty());
}

#[tokio::test]
async fn a_stop_right_before_the_driver_opens_the_pr_holds_it_back() {
    let mut world = World::new("issue-left-stop", vec![issue(1)]);
    let mut workspace = FakeWorkspace::new("C:/w");
    let github = Arc::clone(&world.github);
    workspace.at_push = Some(Box::new(move |_| {
        github.slow_reads(Duration::from_millis(300));
        Ok(())
    }));
    workspace.commit(&branch_of(1));
    world.workspace = Arc::new(workspace);
    world.leaves(1);
    world.run().await;
    let pushed = || !world.workspace.pushes().is_empty();
    world.eventually("the push", pushed).await;
    world.act(Act::Stop { issue: 1 }).await;
    world.until_ended(1, Outcome::Killed).await;
    world.nothing_more().await;
    assert!(world.opened().is_empty() && world.comments(1).is_empty());
    assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
}

#[tokio::test]
async fn a_push_that_is_refused_fails_the_issue_with_that_reason() {
    let mut world = World::new("issue-left-refused", vec![issue(1)]);
    let mut workspace = FakeWorkspace::new("C:/w");
    workspace.at_push = Some(Box::new(|_| anyhow::bail!("protected branch")));
    workspace.commit(&branch_of(1));
    world.workspace = Arc::new(workspace);
    world.leaves(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    let reason = "Its branch could not be pushed: protected branch";
    assert_eq!(world.reasons(), [reason]);
    assert_eq!(world.count(1, "implement"), 1, "no session could help");
    let comments = world.comments(1);
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains(reason), "{}", comments[0]);
    assert!(world.opened().is_empty());
}

#[tokio::test]
async fn a_comment_whose_answer_got_lost_is_not_written_twice() {
    let mut world = World::new("issue-comment-lost", vec![issue(1)]);
    world.gives_up(1);
    world.github.lose_connection();
    world.run().await;
    let written = || !world.comments(1).is_empty();
    world.eventually("the comment", written).await;
    world.nothing_more().await;
    world.github.add_comment(1, "someone", "Me too");
    world.github.go_offline(false);
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.comments(1).len(), 1);
    assert_eq!(world.reasons(), [NO_PR]);
}

#[tokio::test]
async fn the_drivers_own_comment_is_never_taken_for_a_question() {
    let mut world = World::new("issue-comment-asks", vec![issue(1)]);
    world.gives_up(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    // It takes itself off the issue and says nothing: no question, for all the comments there are.
    for _ in 0..2 {
        world.does(1, "implement", |github| {
            github.edit(1, |issue| issue.assignees.clear());
        });
    }
    world.act(go_on(1)).await;
    world.until_sessions(1, "implement", 4).await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.comments(1).len(), 2, "one for each failure");
    // Two failures in a row paused the project.
    world.act(Act::ResumeProject).await;
    world.asks(1);
    world.act(go_on(1)).await;
    world.until_ended(1, Outcome::Stopped).await;
    let question = world.state().kept.items[0].question.clone();
    assert_eq!(question.as_deref(), Some("Which one?"));
}

#[tokio::test]
async fn a_server_that_a_session_left_open_does_not_undo_its_pr() {
    let mut world = World::new("issue-server", vec![issue(1)]);
    let github = Arc::clone(&world.github);
    let work = move || implement(&github, 1, "Open the PR against `milestone/m1`");
    let end = End::Completed {
        result: "ok".to_owned(),
        last: "ok".to_owned(),
        cut: true,
    };
    let script = Script::Then(ends("s", end), Box::new(work));
    world.say(1, "implement", script);
    world.run().await;
    world.until_landed(1).await;
}

#[tokio::test]
async fn an_issue_that_fails_before_its_session_claimed_it_is_kept_for_the_owner() {
    let mut world = World::new("issue-unclaimed", vec![issue(1)]);
    for _ in 0..2 {
        world.say(1, "implement", Script::Outcome(completed("s")));
    }
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.assignees(1), [OWNER]);
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 2);
}

#[tokio::test]
async fn a_session_that_ran_out_of_time_fails_even_with_a_pr() {
    let mut world = World::new("issue-timeout", vec![issue(1)]);
    let github = Arc::clone(&world.github);
    let work = move || implement(&github, 1, "Open the PR against `milestone/m1`");
    let end = ends("s", End::TimedOut);
    world.say(1, "implement", Script::Then(end, Box::new(work)));
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.reasons(), ["Its implement session took too long"]);
    world.nothing_more().await;
    assert_eq!(world.merges(), [], "a failed step is never landed over");
}

#[tokio::test]
async fn a_worktree_that_cannot_be_made_fails_the_issue() {
    let mut world = World::new("issue-worktree", vec![issue(1)]);
    world.workspace = Arc::new(FakeWorkspace::failing("disk full"));
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(
        world.reasons(),
        ["Its worktree could not be made: disk full"]
    );
    assert_eq!(world.workspace.calls().len(), 1, "no use in another try");
    assert!(world.calls().is_empty());
}

#[tokio::test]
async fn only_one_pr_at_a_time_is_brought_to_its_landing() {
    let issues = vec![with_pr(1), with_pr(2)];
    let mut world = World::new("issue-one-landing", issues).at_once(3);
    world.on();
    world.github.run_checks(None);
    for number in [1, 2] {
        world.went_through(number);
        world
            .github
            .edit_pr(100 + number, |pr| pr.ci = CiStatus::Pending);
    }
    world.start().await;
    world.until_ci(1).await;
    world.nothing_more().await;
    let running = world.state().running;
    assert_eq!(running.len(), 1, "each would put the other behind");
    world.github.run_checks(Some(CiStatus::Success));
    world.until_landed(1).await;
    world.until_landed(2).await;
}

#[tokio::test]
async fn a_new_implement_command_counts_from_the_next_issue() {
    let mut world = World::new("issue-settings", vec![issue(1), issue(2)]).at_once(1);
    let (settings, seen) = watch::channel(ProjectSettings::default());
    world.config.settings = seen;
    world.until_killed_at(1, "implement");
    world.run().await;
    world.until_session(1, "implement").await;
    let own = "Do {issue} our way".to_owned();
    settings.send_modify(|now| now.implement = Some(own));
    world.stop_at(1, "implement").await;
    world.until_session(2, "implement").await;
    let (first, second) = (&world.calls()[0], &world.calls()[1]);
    assert!(first.prompt.starts_with("/afterhours:implement 1 auto\n"));
    assert!(second.prompt.starts_with("Do 2 our way\n"));
}

#[tokio::test]
async fn a_worktree_that_needs_the_network_waits_for_it() {
    let mut world = World::new("issue-worktree-offline", vec![issue(1)]);
    // Whatever the setup says, it is no failure while GitHub is away.
    let mut workspace = FakeWorkspace::failing("npm: getaddrinfo ENOTFOUND");
    let github = Arc::clone(&world.github);
    workspace.at_call = Some(Box::new(move |call| {
        if call == 1 {
            github.go_offline(true);
        }
    }));
    world.workspace = Arc::new(workspace);
    world.run().await;
    let waits = |state: &DriverState| {
        let on = state.running.first();
        on.is_some_and(|on| on.now.as_deref() == Some("Waits for GitHub"))
    };
    world.until("it to wait", waits).await;
    world.nothing_more().await;
    assert!(world.state().runs(1));
    let again = || world.workspace.calls().len() > 1;
    world.eventually("another try", again).await;
    world.github.go_offline(false);
    world.until_ended(1, Outcome::Failed).await;
    assert!(world.reasons()[0].contains("ENOTFOUND"));
}

#[tokio::test]
async fn an_issue_that_waits_for_github_keeps_no_other_project_waiting() {
    let mut world = World::new("issue-offline-room", vec![issue(1)]);
    let mut other = World::new("issue-other-room", vec![issue(1)]);
    other.machine = world.machine.clone();
    let github = Arc::clone(&world.github);
    let mut workspace = FakeWorkspace::failing("npm: getaddrinfo ENOTFOUND");
    workspace.at_call = Some(Box::new(move |_| github.go_offline(true)));
    world.workspace = Arc::new(workspace);
    world.run().await;
    let waits = |state: &DriverState| {
        let on = state.running.first();
        on.is_some_and(|on| on.now.as_deref() == Some("Waits for GitHub"))
    };
    world.until("it to wait", waits).await;
    other.run().await;
    other.until_landed(1).await;
    assert!(world.state().runs(1));
}

#[tokio::test]
async fn a_fetch_that_fails_while_the_rest_of_github_answers_gets_more_tries() {
    let mut world = World::new("issue-fetch", vec![issue(1)]);
    // What git really says without a remote.
    let folder = tempfile::tempdir().unwrap();
    let git = crate::worktree::GitWorkspace {
        checkout: folder.path().to_owned(),
        settings: world.config.settings.clone(),
        git_bash: PathBuf::new(),
        timeout: Duration::from_secs(5),
        logs: folder.path().join("logs"),
        changing: Arc::default(),
    };
    let never = crate::runner::KillSignal::never();
    let error = git.prepare(1, "issue/1", "origin/main", never).await;
    let error = error.unwrap_err();
    assert!(is_fetch(&error), "{error:#}");
    world.workspace = Arc::new(FakeWorkspace::failing(&format!("{error:#}")));
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.workspace.calls().len(), MAX_FETCHES as usize);
    assert_eq!(world.state().kept.failures, 1, "in the end it is one");
}

#[tokio::test]
async fn two_failures_in_a_row_pause_the_project() {
    let mut world = World::new("issue-two-fail", vec![issue(1), issue(2), issue(3)]);
    world.gives_up(1);
    world.gives_up(2);
    world.run().await;
    world
        .until("the pause", |state| {
            state.kept.run_state == RunState::Paused
        })
        .await;
    assert_eq!(world.reasons()[2], PAUSED_AFTER_FAILURES);
    world.nothing_more().await;
    assert_eq!(world.count(3, "implement"), 0, "#3 waits for the owner");
    world.act(Act::ResumeProject).await;
    world.until_landed(3).await;
}

#[tokio::test]
async fn a_question_between_two_failures_is_not_counted() {
    let mut world = World::new("issue-fail-ask", vec![issue(1), issue(2)]);
    world.gives_up(1);
    world.asks(2);
    world.run().await;
    world.until_ended(2, Outcome::Stopped).await;
    let kept = world.state().kept;
    assert_eq!((kept.failures, kept.run_state), (1, RunState::Running));
}

#[tokio::test]
async fn a_stop_ends_the_session_and_keeps_the_issue_for_the_owner() {
    let mut world = World::new("issue-stop", vec![issue(1), issue(2)]);
    world.until_killed_at(1, "implement");
    world.until_killed_at(2, "implement");
    world.run().await;
    world.stop_at(1, "implement").await;
    assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
    assert!(world.github.labels_added().is_empty());
    assert_eq!(
        world.assignees(1),
        [OWNER],
        "though no session had claimed it"
    );
    let kept = world.state().kept;
    assert_eq!((kept.failures, kept.run_state), (0, RunState::Running));
    world.until_session(2, "implement").await;
    assert_eq!(world.count(1, "implement"), 1);
}

#[tokio::test]
async fn a_pause_lets_the_issue_finish_and_then_waits() {
    // #2 starts only after #1, not while that waits for CI.
    let mut world = World::new("issue-pause", vec![issue(1), blocked(2, 1)]);
    world.github.run_checks(None);
    world.run().await;
    world.until_ci(1).await;
    world.act(Act::PauseProject).await;
    assert_eq!(world.state().kept.run_state, RunState::Pausing);
    world.github.run_checks(Some(CiStatus::Success));
    world
        .until("the pause", |state| {
            state.kept.run_state == RunState::Paused
        })
        .await;
    assert_eq!(world.merges().len(), 1, "#1 landed");
    world.nothing_more().await;
    assert_eq!(world.count(2, "implement"), 0);
}

#[tokio::test]
async fn a_read_from_before_the_drivers_own_change_never_shows() {
    let mut world = World::new("read-stale", vec![issue(1)]);
    world.start().await;
    world
        .until("the first read", |state| state.snapshot.is_some())
        .await;
    let title = |state: &DriverState| state.issue(1).unwrap().title;
    let first = title(&world.state());
    let retitle = |title: &str| {
        let title = title.to_owned();
        world.github.edit(1, |issue| issue.title = title);
    };
    world.github.slow_reads(Duration::from_millis(300));
    retitle("Before");
    let reads = world.github.reads();
    let begun = || world.github.reads() > reads;
    world.eventually("a read that sees it", begun).await;
    // What the driver does itself counts from here on.
    retitle("After");
    world.driver().shared.outdated();
    let mut state = world.driver().subscribe();
    let next = state.wait_for(|state| title(state) != first).await.unwrap();
    assert_eq!(title(&next), "After");
}

#[tokio::test]
async fn the_idle_driver_wakes_when_github_changes() {
    let mut waiting = issue(1);
    waiting.labels = vec![NEEDS_DESIGN.to_owned()];
    let mut world = World::new("issue-wakes", vec![waiting]);
    world.run().await;
    world.nothing_more().await;
    assert!(world.calls().is_empty(), "nothing is ready");
    world.github.edit(1, |issue| issue.labels.clear());
    world.until_landed(1).await;
}

// The usage limit, and claude that cannot work.

/// The usage limit resets so many seconds from now. The driver takes a reset that has passed for
/// a limit that is still on, so a test that waits for one asks for this when the session starts.
fn limit(session: &str, seconds: u64) -> Script {
    let resets_at = Some(now_unix() + seconds);
    Script::Outcome(ends(session, End::UsageLimit { resets_at }))
}

#[tokio::test]
async fn a_usage_limit_waits_for_the_reset_and_goes_on_in_the_same_session() {
    let mut world = World::new("issue-limit", vec![issue(1)]);
    world.say_then(1, "implement", || limit("s1", 2));
    world.run().await;
    world.until_waits(1, "Waits for Claude's limit").await;
    world.until_landed(1).await;
    let calls = world.calls_of(1, "implement");
    assert_eq!(calls[1].resume.as_deref(), Some("s1"));
    assert_eq!(calls[1].prompt, LIMIT_RESET_PROMPT);
    assert_eq!(calls[1].transcript, calls[0].transcript, "the same step");
    assert_eq!(world.steps(1).len(), 3);
    assert_eq!(world.state().kept.failures, 0, "a limit is no failure");
}

/// The plugin's hook holds a session with a contract until its PR or its question is there.
#[tokio::test]
async fn an_implement_session_has_a_contract_in_every_turn_and_no_other_session_has_one() {
    let mut world = World::new("issue-contract", vec![issue(1)]);
    world.say(1, "implement", limit("s1", 3600));
    let lost = failed(Some("s1"), "API Error: 500 Internal server error.");
    world.say(1, "implement", Script::Outcome(lost));
    world.leaves(1);
    world.github.run_checks(Some(CiStatus::Failure));
    world.does(1, "ci", |github| {
        github.run_checks(Some(CiStatus::Success));
        fix(github, 1);
    });
    world.run().await;
    world.until_waits(1, "Waits for Claude's limit").await;
    world.machine.try_anew();
    world.until_ready().await;
    // The round's PR, with the number the fake gives it.
    const PR: u64 = 102;
    let contract = Contract {
        issue: 1,
        branch: branch_of(1),
    };
    let calls = world.calls_of(1, "implement");
    let prompts: Vec<_> = calls.iter().map(|call| call.prompt.as_str()).collect();
    assert_eq!(prompts[1..3], [LIMIT_RESET_PROMPT, CONNECTED_PROMPT]);
    assert_eq!(calls.len(), 4, "the last one goes on without a PR");
    for call in world.calls() {
        let (_, step) = whose(&call);
        let expected = (step == "implement").then(|| contract.clone());
        assert_eq!(call.contract, expected, "{step}: {}", call.prompt);
    }
    for (number, step) in [(1, "review"), (1, "ci"), (PR, "finish")] {
        assert_eq!(world.count(number, step), 1, "{step}");
    }
}

#[tokio::test]
async fn a_usage_limit_holds_every_project_on_the_pc() {
    let mut first = World::new("limit-first", vec![issue(1), issue(2)]).at_once(2);
    first.say(1, "implement", limit("s1", 3600));
    first.say(2, "implement", limit("s2", 3600));
    first.run().await;
    let waits = |state: &DriverState| {
        let on = state.running.first();
        on.is_some_and(|on| on.now.as_deref() == Some("Waits for Claude's limit"))
    };
    first.until("the limit", waits).await;
    let mut second = World::new("limit-second", vec![issue(1)]);
    second.machine = first.machine.clone();
    second.run().await;
    second.nothing_more().await;
    assert!(second.calls().is_empty(), "the account is the same");
    assert!(first.calls().len() <= 2);
}

#[tokio::test]
async fn a_session_that_loses_its_sign_in_goes_on_once_the_owner_signed_in() {
    let mut world = World::new("issue-signed-out", vec![issue(1)]);
    world.config.claude_again = Duration::from_secs(3600);
    let error = "API Error: 401 authentication_error · Please run /login";
    world.say(1, "implement", Script::Outcome(failed(Some("s1"), error)));
    world.run().await;
    let waits = |state: &DriverState| {
        let on = state.running.first();
        on.is_some_and(|on| on.now.as_deref() == Some("Waits for Claude"))
    };
    world.until("it to wait", waits).await;
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 1, "it waits");
    let problem = world.machine.claude().problem.unwrap();
    assert_eq!(problem.kind, ProblemKind::ClaudeSignedOut);

    // That it looks fine on this PC says nothing.
    world.machine.signed_in(None, None);
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 1, "it still waits");
    // The owner's Try again.
    world.machine.works();
    world.until_landed(1).await;
    let calls = world.calls_of(1, "implement");
    assert_eq!(calls[1].resume.as_deref(), Some("s1"));
    assert_eq!(calls[1].prompt, CONNECTED_PROMPT);
    assert_eq!(world.state().kept.failures, 0);
    assert_eq!(world.steps(1).len(), 3, "all in the same steps");
}

/// Longer than Claude Code itself tries, and for longer than a silent session may.
#[tokio::test]
async fn an_outage_of_claude_is_no_failure() {
    let down = "API Error: Repeated 529 Overloaded errors. The API is at capacity.";
    let broken = "API Error: 500 Internal server error. This is a server-side issue.";
    let mut world = World::new("issue-outage", vec![issue(1), issue(2)]).at_once(2);
    for _ in 0..3 {
        let spoken = failed(Some("s1"), down);
        world.say(1, "implement", Script::Outcome(spoken));
    }
    for _ in 0..6 {
        world.say(2, "implement", Script::Silent(failed(None, broken)));
    }
    world.run().await;
    world.until_landed(1).await;
    world.until_landed(2).await;
    let calls = world.calls_of(1, "implement");
    assert_eq!(calls.len(), 4);
    for call in &calls[1..] {
        assert_eq!(
            call.resume.as_deref(),
            Some("s1"),
            "what it did is not lost"
        );
        assert_eq!(call.prompt, CONNECTED_PROMPT);
    }
    let calls = world.calls_of(2, "implement");
    assert_eq!(calls.len(), 7);
    assert!(calls.iter().all(|call| call.prompt == calls[0].prompt));
    assert_eq!(world.state().kept.failures, 0);
    assert!(world.reasons().is_empty(), "{:?}", world.reasons());
    assert_eq!(world.machine.claude().problem, None);
}

#[tokio::test]
async fn the_first_word_of_a_session_lets_the_others_in_again() {
    let mut world = World::new("issue-first-word", vec![issue(1), issue(2)]).at_once(2);
    // Without the word the second one would come ten seconds after the first.
    world.config.claude_again = Duration::from_secs(1);
    for number in [1, 2] {
        let away = failed(None, "API Error: Request timed out.");
        world.say(number, "implement", Script::Silent(away));
        world.until_killed_at(number, "implement");
    }
    world.run().await;
    world.until_sessions(1, "implement", 2).await;
    world.until_sessions(2, "implement", 2).await;
    assert_eq!(world.machine.claude().problem, None);
}

/// Something in its conversation breaks Claude, while others work.
#[tokio::test]
async fn a_session_that_breaks_again_while_others_get_through_has_failed() {
    let mut world = World::new("issue-alone", vec![issue(1)]).at_once(4);
    let mut others = Vec::new();
    for _ in 0..3 {
        let never = crate::runner::KillSignal::never();
        others.push(world.machine.enter(&never, |_| {}).await.unwrap());
    }
    let error = "API Error: 500 Internal server error";
    let broke = || failed(Some("s1"), error);
    for _ in 0..3 {
        world.say(1, "implement", Script::Outcome(broke()));
    }
    for other in others {
        let gets_through = Box::new(move || other.done());
        world.say(1, "implement", Script::Then(broke(), gets_through));
    }
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.count(1, "implement"), 6, "alone it is no failure");
    assert_eq!(world.reasons(), [format!("Its session failed: {error}")]);
}

#[tokio::test]
async fn a_session_that_ended_without_a_word_starts_again() {
    let mut world = World::new("issue-silent", vec![issue(1)]);
    let silent = || Script::Silent(failed(None, "exit code 1"));
    world.say(1, "implement", silent());
    world.say(1, "implement", silent());
    world.run().await;
    world.until_landed(1).await;
    let calls = world.calls_of(1, "implement");
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|call| call.resume.is_none()));
    assert_eq!(calls[0].prompt, calls[2].prompt, "the same again");
    assert_eq!(world.state().kept.failures, 0);
}

#[tokio::test]
async fn a_session_that_never_says_a_word_fails_in_the_end() {
    let mut world = World::new("issue-silent-ever", vec![issue(1)]);
    for _ in 0..4 {
        world.say(1, "implement", Script::Silent(failed(None, "exit code 1")));
    }
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.count(1, "implement"), 4);
    assert_eq!(world.reasons(), ["Its session failed: exit code 1"]);
}

#[tokio::test]
async fn a_session_that_worked_and_broke_has_failed() {
    let mut world = World::new("issue-worked-and-broke", vec![issue(1)]);
    let broke = failed(Some("s1"), "exit code 1");
    world.say(1, "implement", Script::Outcome(broke));
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.count(1, "implement"), 1, "no second try");
    assert_eq!(world.reasons(), ["Its session failed: exit code 1"]);
    assert_eq!(world.state().kept.failures, 1);
}

// CI.

#[tokio::test]
async fn a_pr_whose_review_did_not_happen_does_not_land() {
    let mut world = World::new("review-not-done", vec![issue(1)]);
    let end = End::Completed {
        result: "Review not done: the code-review skill is switched off.".to_owned(),
        last: String::new(),
        cut: false,
    };
    world.say(1, "review", Script::Outcome(ends("s-review", end)));
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    let reason = "It was not reviewed: the code-review skill is switched off";
    assert_eq!(world.reasons(), [reason]);
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    // The owner switched it on again.
    world.act(go_on(1)).await;
    world.until_landed(1).await;
    assert_eq!(world.count(1, "review"), 2);
}

#[tokio::test]
async fn red_ci_gets_a_session_until_it_is_green() {
    let mut world = World::new("ci-fixed", vec![issue(1)]);
    world.github.run_checks(Some(CiStatus::Failure));
    world.does(1, "ci", |github| {
        github.run_checks(Some(CiStatus::Success));
        fix(github, 1);
    });
    world.run().await;
    world.until_landed(1).await;
    let calls = world.calls_of(1, "ci");
    assert_eq!(calls[0].prompt, "/afterhours:fix-ci 101");
    assert_eq!(calls[0].transcript, transcript(1, "ci-1.jsonl"));
    assert_eq!(calls.len(), 1);
    assert_eq!(
        world.steps(1)[2..],
        [(Step::Ci, 1, DONE), (Step::Ci, 2, DONE)]
    );
    assert_eq!(world.merges(), [(101, "h1+fix".to_owned())]);
}

#[tokio::test]
async fn ci_that_stays_red_is_the_owners_turn() {
    let mut world = World::new("ci-red", vec![issue(1)]);
    world.github.run_checks(Some(CiStatus::Failure));
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.count(1, "ci"), MAX_FIX_CI as usize);
    let reason = "Its checks are still red after 3 tries to fix them";
    assert_eq!(world.reasons(), [reason]);
    // Green later on its own: still nothing lands over the failed step.
    world.github.edit_pr(101, |pr| pr.ci = CiStatus::Success);
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn a_session_that_found_no_fix_ends_the_issue() {
    let mut world = World::new("ci-no-fix", vec![issue(1)]);
    world.github.run_checks(Some(CiStatus::Failure));
    world.does(1, "ci", |_| {});
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.count(1, "ci"), 1);
    assert!(world.reasons()[0].contains("found no fix"));
}

#[tokio::test]
async fn a_repository_without_checks_is_waited_for_only_once() {
    let mut world = World::new("ci-none", vec![issue(1), blocked(2, 1)]);
    world.github.run_checks(None);
    let grace = Duration::from_secs(1);
    world.config.no_checks_grace = grace;
    for number in [1, 2] {
        world.does(number, "implement", move |github| {
            implement(github, number, "Open the PR against `milestone/m1`");
            github.edit_pr(100 + number, |pr| pr.ci = CiStatus::None);
        });
    }
    let (reviewed, reviews) = std::sync::mpsc::channel();
    for number in [1, 2] {
        let reviewed = reviewed.clone();
        world.does(number, "review", move |_| {
            reviewed.send(Instant::now()).unwrap();
        });
    }
    world.run().await;
    let waited = async |number| {
        world.until_landed(number).await;
        reviews.recv().unwrap().elapsed()
    };
    assert!(waited(1).await >= grace, "checks may still come");
    assert!(waited(2).await < grace);
    assert!(world.state().kept.no_checks.round);
}

#[tokio::test]
async fn github_that_is_away_does_not_look_like_a_repository_without_checks() {
    let mut world = World::new("ci-away", vec![issue(1)]);
    world.config.no_checks_grace = Duration::from_secs(1);
    world.github.run_checks(None);
    world.does(1, "review", |github| {
        github.edit_pr(101, |pr| pr.ci = CiStatus::None);
    });
    world.run().await;
    world.until_ci(1).await;
    world.github.go_offline(true);
    world
        .until("the failed read", |state| state.read_error.is_some())
        .await;
    tokio::time::sleep(world.config.no_checks_grace).await;
    world.nothing_more().await;
    let state = world.state();
    assert!(state.runs(1) && !state.kept.no_checks.round);
}

#[tokio::test]
async fn a_pr_that_closes_while_ci_runs_ends_the_run() {
    let mut world = World::new("ci-closed", vec![issue(1)]);
    world.github.run_checks(None);
    world.run().await;
    world.until_ci(1).await;
    world.github.edit_pr(101, |pr| pr.state = PrState::Closed);
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.reasons(), ["Its PR was closed"]);
}

#[tokio::test]
async fn an_issue_that_closes_while_its_session_runs_did_not_fail() {
    let mut world = World::new("issue-closes", vec![issue(1)]);
    world.does(1, "implement", |github| {
        github.edit(1, |issue| issue.open = false);
    });
    world.run().await;
    world.until_ended(1, Outcome::Done).await;
    assert_eq!(world.steps(1).len(), 1, "nothing is left to review");
    assert!(world.reasons().is_empty());
    assert_eq!(world.state().kept.failures, 0);
}

#[tokio::test]
async fn an_issue_that_moves_to_another_milestone_goes_on() {
    let mut world = World::new("issue-moves", vec![issue(1)]);
    world.does(1, "review", |github| {
        github.edit(1, |issue| issue.milestone = None);
    });
    world.run().await;
    world.until_ended(1, Outcome::Done).await;
    assert_eq!(world.steps(1).len(), 3, "implement, review, ci");
    assert!(world.reasons().is_empty());
    // It is one by itself now: its PR waits for the owner.
    assert_eq!(world.github.pr(101).base_branch, "main");
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn work_starts_from_the_repositorys_own_default_branch() {
    let mut world = World::new("issue-trunk", vec![issue(1)]);
    let trunk = |repo: &mut crate::github::Repo| repo.default_branch = "trunk".to_owned();
    world.github.edit_repo(trunk);
    world.github.edit(1, |issue| issue.milestone = None);
    world.start().await;
    world.act(Act::RunIssue { issue: 1 }).await;
    world.until_session(1, "implement").await;
    assert_eq!(world.workspace.calls()[0].2, "origin/trunk");
    let call = &world.calls()[0];
    assert!(call.prompt.contains("Open the PR against `trunk`"));
    assert_eq!(call.default_branch, "trunk");
}

/// An issue whose text names the branch to work on.
fn on_branch(number: u64, branch: &str) -> Issue {
    let body = format!("Branch `{branch}` · size S\n\nText");
    Issue {
        body,
        ..issue(number)
    }
}

#[tokio::test]
async fn an_issue_that_names_the_default_branch_gets_one_of_its_own() {
    let mut world = World::new("branch-main", vec![on_branch(1, "main")]);
    world.until_killed_at(1, "implement");
    world.run().await;
    world.until_session(1, "implement").await;
    assert_eq!(world.workspace.calls()[0].1, "issue/1");
    assert!(world.calls()[0].prompt.contains("on branch `issue/1`"));
}

#[tokio::test]
async fn two_issues_that_name_one_branch_get_a_worktree_each() {
    let issues = vec![on_branch(1, "feat/parser"), on_branch(2, "feat/parser")];
    let mut world = World::new("branch-twins", issues).at_once(2);
    world.until_killed_at(1, "implement");
    world.until_killed_at(2, "implement");
    world.run().await;
    world.until_session(1, "implement").await;
    world.until_session(2, "implement").await;
    let mut branches: Vec<String> = world.workspace.calls().into_iter().map(|on| on.1).collect();
    branches.sort();
    assert_eq!(branches, ["feat/parser", "feat/parser-2"]);
}

#[tokio::test]
async fn an_issue_that_failed_on_a_landed_ones_branch_is_not_landed() {
    let issues = vec![on_branch(1, "feat/parser"), on_branch(2, "feat/parser")];
    let mut world = World::new("branch-later", issues);
    world.gives_up(2);
    world.run().await;
    world.until_landed(1).await;
    world.until_ended(2, Outcome::Failed).await;
    world.until_partial().await;
    assert!(!world.state().issue(2).unwrap().landed);
    let failed = world.state().kept.item(2, ItemKind::Failed).cloned();
    assert!(failed.is_some(), "the owner hears of it");
    let pr = world.round().pr.unwrap();
    let body = world.github.pr(pr).body;
    assert!(
        body.contains("Closes #1") && !body.contains("Closes #2"),
        "{body}"
    );
}

#[tokio::test]
async fn a_pr_from_another_branch_than_the_worktrees_is_the_owners_turn() {
    let mut world = World::new("branch-other", vec![issue(1)]);
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `milestone/m1`");
        github.edit_pr(101, |pr| pr.head_branch = "fix/better".to_owned());
    });
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(
        world.reasons(),
        [
            "Its PR #101 comes from the branch `fix/better`, not from its worktree's \
          `issue/1-issue-1`"
        ]
    );
    assert_eq!(world.count(1, "review"), 0, "no review for nothing");
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    // Continue goes on with the PR as it is.
    world.act(go_on(1)).await;
    world.until_landed(1).await;
    assert_eq!(world.workspace.calls().last().unwrap().1, "fix/better");
}

#[tokio::test]
async fn an_answer_reaches_the_session_though_an_old_pr_had_the_same_branch() {
    let mut world = World::new("branch-old", vec![on_branch(2, "feat/parser")]);
    world.github.put_pr(PullRequest {
        state: PrState::Merged,
        merged_at: Some(1),
        head_branch: "feat/parser".to_owned(),
        body: "Closes #12".to_owned(),
        ..green_pr(90)
    });
    world.asks(2);
    world.run().await;
    world.until_ended(2, Outcome::Stopped).await;
    world.act(go_on_with(2, "Take the first")).await;
    world.until_sessions(2, "implement", 2).await;
    let calls = world.calls_of(2, "implement");
    assert_eq!(calls[1].resume.as_deref(), Some("implement-2"));
    assert_eq!(calls[0].cwd, calls[1].cwd);
}

// The landing.

#[tokio::test]
async fn a_pr_behind_its_milestones_branch_is_updated_and_checked_again_first() {
    let mut world = World::new("land-behind", vec![issue(1)]);
    world.does(1, "review", |github| {
        github.edit_pr(101, |pr| pr.behind = Some(2));
    });
    world.run().await;
    world.until_landed(1).await;
    let updated = Write::UpdateBranch {
        pr: 101,
        head: "h1".to_owned(),
    };
    assert_eq!(world.wrote(|write| *write == updated), 1);
    let head = format!("h1+{ROUND}");
    assert_eq!(world.merges(), [(101, head)], "the head that passed");
    assert_eq!(world.steps(1).len(), 4, "CI ran twice");
}

#[tokio::test]
async fn a_pr_that_always_falls_behind_is_the_owners_turn_in_the_end() {
    let mut world = World::new("land-behind-ever", vec![issue(1)]);
    // Whenever its checks pass, something else has landed.
    world.github.run_checks(None);
    let github = Arc::clone(&world.github);
    let others = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let issue = github.issue(1);
            if !issue.assignees.is_empty() && github.pr(101).ci == CiStatus::Pending {
                github.edit_pr(101, |pr| {
                    pr.behind = Some(1);
                    pr.ci = CiStatus::Success;
                });
            }
        }
    });
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    others.abort();
    let reason = &world.reasons()[0];
    assert!(reason.contains("fell behind 3 times"), "{reason}");
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn a_landing_that_github_could_not_decide_is_tried_again() {
    let mut world = World::new("land-undecided", vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    let behind = |pr: &mut PullRequest| {
        pr.merge_state = MergeState::Behind;
        pr.behind = Some(1);
    };
    world.github.edit_pr(101, behind);
    let mut workspace = FakeWorkspace::new("C:/w").with_worktree(&branch_of(1));
    let github = Arc::clone(&world.github);
    workspace.at_call = Some(Box::new(move |call| {
        if call == 1 {
            github.edit_pr(101, |pr| {
                pr.merge_state = MergeState::Unknown;
                pr.behind = None;
            });
        }
    }));
    world.workspace = Arc::new(workspace);
    world.start().await;
    world.until("its run", |state| state.runs(1)).await;
    world.until("its end", |state| !state.runs(1)).await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    world.github.edit_pr(101, behind);
    world.until_landed(1).await;
}

#[tokio::test]
async fn checks_that_turn_red_at_a_head_that_passed_get_a_session() {
    let mut world = World::new("land-red-again", vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    world.github.run_checks(None);
    world.github.edit_pr(101, |pr| pr.ci = CiStatus::Pending);
    world.start().await;
    world.until_ci(1).await;
    world.github.edit_pr(101, |pr| {
        pr.ci = CiStatus::Success;
        pr.unresolved_threads = 1;
    });
    world.until("its end", |state| !state.runs(1)).await;
    world.github.run_checks(Some(CiStatus::Success));
    world.github.edit_pr(101, |pr| {
        pr.ci = CiStatus::Failure;
        pr.unresolved_threads = 0;
    });
    world.until_landed(1).await;
    assert_eq!(world.count(1, "ci"), 1);
}

#[tokio::test]
async fn red_ci_after_an_update_is_fixed_before_the_landing() {
    let mut world = World::new("land-behind-red", vec![issue(1)]);
    world.does(1, "review", |github| {
        github.edit_pr(101, |pr| {
            pr.behind = Some(2);
            pr.ci = CiStatus::Success;
        });
        github.run_checks(Some(CiStatus::Failure));
    });
    world.does(1, "ci", |github| {
        github.run_checks(Some(CiStatus::Success));
        fix(github, 1);
    });
    world.run().await;
    world.until_landed(1).await;
    assert_eq!(world.count(1, "ci"), 1);
    assert_eq!(world.merges(), [(101, format!("h1+{ROUND}+fix"))]);
}

#[tokio::test]
async fn two_issues_that_land_at_the_same_time_are_checked_together() {
    let mut world = World::new("land-two", vec![issue(1), issue(2)]).at_once(2);
    world.github.run_checks(None);
    world.run().await;
    world.until_ci(1).await;
    world.until_ci(2).await;
    world.github.run_checks(Some(CiStatus::Success));
    world.until_landed(1).await;
    world.until_landed(2).await;
    // Whichever came second was brought up to the first one, and its checks ran again.
    let updates = world.wrote(|write| matches!(write, Write::UpdateBranch { .. }));
    assert_eq!(updates, 1);
    assert!(world.merges()[1].1.ends_with(&format!("+{ROUND}")));
}

#[tokio::test]
async fn a_pr_in_conflict_gets_one_session_then_lands_or_waits() {
    for (log, resolves) in [("land-conflict", true), ("land-conflict-stays", false)] {
        let mut world = World::new(log, vec![issue(1)]);
        let conflict = |pr: &mut PullRequest| pr.merge_state = MergeState::Dirty;
        world.does(1, "review", move |github| github.edit_pr(101, conflict));
        if !resolves {
            world.does(1, "ci", |_| {});
        }
        world.run().await;
        if resolves {
            world.until_landed(1).await;
        } else {
            world.until_ended(1, Outcome::Failed).await;
            assert!(world.reasons()[0].contains("could not resolve"));
            world.nothing_more().await;
            assert_eq!(world.merges(), []);
        }
        let calls = world.calls_of(1, "ci");
        assert_eq!(calls.len(), 1, "one session");
        assert_eq!(calls[0].prompt, conflict_prompt(101));
    }
}

#[tokio::test]
async fn a_comment_by_someone_else_never_lands_unseen() {
    let mut world = World::new("land-comment", vec![issue(1)]);
    world.does(1, "review", |github| {
        let alice = || vec!["alice".to_owned()];
        github.edit_pr(101, |pr| pr.comment_authors = alice());
    });
    world.run().await;
    world.until_ended(1, Outcome::Done).await;
    assert!(
        world.reasons()[0].contains("alice"),
        "{:?}",
        world.reasons()
    );
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    assert_eq!(world.state().kept.failures, 0);

    world.act(Act::LandAnyway { issue: 1 }).await;
    world.until_landed(1).await;
    assert!(world.reasons().is_empty());
}

/// Issues with green PRs whose review left a finding open, and the driver has listed them.
async fn with_findings(log: &str, issues: &[u64]) -> World {
    let mut world = World::new(log, issues.iter().map(|&issue| with_pr(issue)).collect());
    world.on();
    for &issue in issues {
        world.went_through(issue);
        world
            .github
            .edit_pr(100 + issue, |pr| pr.unresolved_threads = 1);
    }
    world.start().await;
    let count = issues.len();
    world
        .until("the items", |state| state.kept.items.len() == count)
        .await;
    world
}

#[tokio::test]
async fn both_prs_that_the_owner_lets_land_do_though_the_first_puts_the_second_behind() {
    let world = with_findings("land-approved-two", &[1, 2]).await;
    // GitHub answers before the update of the second one's branch is done.
    world.github.update_late(2);
    world.act(Act::LandAnyway { issue: 1 }).await;
    world.act(Act::LandAnyway { issue: 2 }).await;
    world.until_landed(1).await;
    world.until_landed(2).await;
    let updated = format!("h2+{ROUND}");
    let merges = [(101, "h1".to_owned()), (102, updated)];
    assert_eq!(world.merges(), merges);
    assert!(world.reasons().is_empty(), "{:?}", world.reasons());
}

#[tokio::test]
async fn a_push_after_the_drivers_own_update_ends_the_owners_word() {
    let world = with_findings("land-approved-pushed", &[1]).await;
    world.github.run_checks(None);
    world.github.edit_pr(101, |pr| pr.behind = Some(1));
    world.act(Act::LandAnyway { issue: 1 }).await;
    let updated = format!("h1+{ROUND}");
    world
        .until("the word for the updated head", |state| {
            let word = state.kept.approved.get(&101);
            word.is_some_and(|word| word.head == updated)
        })
        .await;
    world.github.edit_pr(101, |pr| {
        pr.head_commit = "other".to_owned();
        pr.ci = CiStatus::Success;
    });
    world
        .until("the owner's turn again", |state| {
            state.kept.item(1, ItemKind::Look).is_some() && state.running.is_empty()
        })
        .await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn an_objection_while_the_checks_run_ends_the_owners_word() {
    let world = with_findings("land-approved-objection", &[1]).await;
    world.github.run_checks(None);
    world.github.edit_pr(101, |pr| pr.behind = Some(1));
    world.act(Act::LandAnyway { issue: 1 }).await;
    let updated = format!("h1+{ROUND}");
    world
        .until("the word for the updated head", |state| {
            let word = state.kept.approved.get(&101);
            word.is_some_and(|word| word.head == updated)
        })
        .await;
    world.github.edit_pr(101, |pr| {
        pr.reviewers.push("eve".to_owned());
        pr.ci = CiStatus::Success;
    });
    world
        .until("the owner's turn again", |state| {
            state.kept.item(1, ItemKind::Look).is_some() && state.running.is_empty()
        })
        .await;
    world.nothing_more().await;
    assert_eq!(world.reasons(), ["eve commented"]);
    assert_eq!(world.merges(), []);

    world.act(Act::LandAnyway { issue: 1 }).await;
    world.until_landed(1).await;
}

#[tokio::test]
async fn the_owners_word_does_not_cover_what_the_page_did_not_show_yet() {
    let world = with_findings("land-approved-unseen", &[1]).await;
    world.github.slow_reads(Duration::from_millis(500));
    world
        .github
        .edit_pr(101, |pr| pr.reviewers.push("eve".to_owned()));
    let text = world.refuses(Act::LandAnyway { issue: 1 }).await;
    assert_eq!(text, "eve commented.");
    world.github.slow_reads(Duration::ZERO);
    world
        .until("the new reason", |state| {
            let item = state.kept.item(1, ItemKind::Look);
            item.is_some_and(|item| item.reason == "eve commented")
        })
        .await;
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn a_review_by_someone_else_never_lands_unseen() {
    let mut world = World::new("land-review", vec![issue(1)]);
    world.does(1, "review", |github| {
        github.edit_pr(101, |pr| pr.reviewers.push("alice".to_owned()));
    });
    world.run().await;
    world.until_ended(1, Outcome::Done).await;
    assert_eq!(world.reasons(), ["alice commented"]);
    world.nothing_more().await;
    assert_eq!(world.merges(), []);

    world.act(Act::LandAnyway { issue: 1 }).await;
    world.until_landed(1).await;
}

#[tokio::test]
async fn an_open_finding_waits_for_the_owner_until_it_is_settled() {
    let mut world = World::new("land-threads", vec![issue(1)]);
    world.does(1, "review", |github| {
        github.edit_pr(101, |pr| pr.unresolved_threads = 2);
    });
    world.run().await;
    world.until_ended(1, Outcome::Done).await;
    assert_eq!(world.state().kept.items[0].kind, ItemKind::Look);
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    // The owner resolves them on GitHub.
    world.github.edit_pr(101, |pr| pr.unresolved_threads = 0);
    world.until_landed(1).await;
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn what_the_owner_let_land_is_checked_again_once_it_changed() {
    let mut world = World::new("land-approved-moved", vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    world.github.edit_pr(101, |pr| {
        pr.unresolved_threads = 1;
        pr.ci = CiStatus::Pending;
    });
    world.github.run_checks(None);
    world.start().await;
    world
        .until("the item", |state| !state.kept.items.is_empty())
        .await;
    world.act(Act::LandAnyway { issue: 1 }).await;
    // Somebody pushes before its checks are through.
    world.github.edit_pr(101, |pr| {
        pr.head_commit = "other".to_owned();
        pr.ci = CiStatus::Success;
    });
    world
        .until("the owner's turn again", |state| {
            state.kept.item(1, ItemKind::Look).is_some() && state.running.is_empty()
        })
        .await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn a_refused_merge_is_tried_again_only_once_the_owner_dealt_with_it() {
    let mut world = World::new("land-refused", vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    world.github.fail_merges("405");
    world.start().await;
    world
        .until("the item", |state| !state.kept.items.is_empty())
        .await;
    assert!(world.reasons()[0].starts_with("GitHub refused the merge"));
    world.github.allow_merges();
    world.nothing_more().await;
    assert_eq!(world.merges().len(), 1, "once per head");
    world.act(dismiss(1, TurnKind::Failed)).await;
    world.until_landed(1).await;
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn a_merge_that_github_refuses_in_an_issues_own_run_fails_it() {
    let mut world = World::new("land-refused-run", vec![issue(1)]);
    world.github.fail_merges("405");
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    assert!(world.reasons()[0].starts_with("GitHub refused the merge"));
    world.github.allow_merges();
    world.nothing_more().await;
    assert_eq!(world.merges().len(), 1);
}

#[tokio::test]
async fn a_pr_that_was_through_is_brought_up_to_date_and_lands_between_issues() {
    let mut world = World::new("land-between", vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    world.github.edit_pr(101, |pr| pr.behind = Some(1));
    world.start().await;
    world.until_landed(1).await;
    assert!(world.calls_for(1).is_empty(), "no session for that");
    let updates = world.wrote(|write| matches!(write, Write::UpdateBranch { .. }));
    assert_eq!(updates, 1);
    assert_eq!(world.merges(), [(101, format!("h1+{ROUND}"))]);
}

#[tokio::test]
async fn a_wrong_base_that_github_did_not_change_is_tried_again_at_the_next_read() {
    let mut world = World::new("land-base-again", vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    world.github.edit_pr(101, |pr| {
        pr.base_branch = "main".to_owned();
        pr.unresolved_threads = 1;
    });
    world.github.fail_retargets(1);
    world.start().await;
    let tries = || world.wrote(|write| matches!(write, Write::Retarget { .. }));
    world.eventually("the second try", || tries() == 2).await;
    world.nothing_more().await;
    assert_eq!(tries(), 2, "done once it worked");
    assert_eq!(world.github.pr(101).base_branch, ROUND);
}

#[tokio::test]
async fn a_pr_that_was_through_waits_while_its_milestone_is_off() {
    let mut world = World::new("land-off", vec![with_pr(1)]);
    world.keep(|kept| {
        kept.run_state = RunState::Idle;
        kept.entries[0].on = false;
    });
    world.went_through(1);
    world.start().await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    world.act(run_m1()).await;
    world.until_landed(1).await;
}

#[tokio::test]
async fn a_stop_while_github_is_read_for_the_landing_still_counts() {
    let mut world = World::new("land-stop", vec![issue(1)]);
    world.does(1, "review", |github| {
        github.edit_pr(101, |pr| pr.ci = CiStatus::Success);
    });
    world.github.slow_reads(Duration::from_millis(200));
    world.run().await;
    let passed = |world: &World| {
        let steps = world.log().steps_for_issue(1).unwrap();
        let last = steps.last();
        last.is_some_and(|last| last.step == Step::Ci && last.outcome == DONE)
    };
    world.eventually("the checks", || passed(&world)).await;
    world.act(Act::Stop { issue: 1 }).await;
    world.until_ended(1, Outcome::Killed).await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn an_open_pr_that_afterhours_never_reviewed_does_not_land() {
    let mut world = World::new("land-foreign", vec![with_pr(1)]);
    world.on();
    world.start().await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn a_pr_that_closes_a_running_issue_too_does_not_land() {
    let mut twin = with_pr(2);
    twin.pull_requests = with_pr(1).pull_requests;
    let mut world = World::new("land-shared", vec![with_pr(1), twin]).at_once(2);
    world.on();
    world.cut_off(1, Step::Review, Some("s"), None);
    world.step_on(&branch_of(1), 2, Step::Ci, None, DONE);
    world.until_killed_at(1, "review");
    world.start().await;
    world.until_session(1, "review").await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    assert!(!world.state().runs(2));
}

#[tokio::test]
async fn a_session_that_took_the_wrong_base_is_put_right() {
    let mut world = World::new("land-base", vec![issue(1)]);
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `main`");
    });
    let (reviewed, base) = std::sync::mpsc::channel();
    world.does(1, "review", move |github| {
        reviewed.send(github.pr(101).base_branch).unwrap();
    });
    world.run().await;
    world.until_landed(1).await;
    assert_eq!(base.recv().unwrap(), ROUND, "the review sees its own work");
}

#[tokio::test]
async fn github_that_is_away_during_the_landing_only_makes_it_wait() {
    let mut world = World::new("land-offline", vec![issue(1)]);
    world.github.run_checks(None);
    world.run().await;
    world.until_ci(1).await;
    world.github.edit_pr(101, |pr| pr.ci = CiStatus::Success);
    world.github.go_offline(true);
    let away = |state: &DriverState| state.read_error.as_ref().is_some_and(|on| on.offline);
    world.until("the failed read", away).await;
    world.nothing_more().await;
    assert!(world.state().runs(1), "no failure");
    // The owner gets an answer, not a wait.
    let refused = world.driver().act(merge_at(101, "h1")).await.unwrap_err();
    assert_eq!(refused.kind, ActErrorKind::Github);
    world.github.go_offline(false);
    world.until_landed(1).await;
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn a_lost_sign_in_to_github_is_no_failure() {
    // #1 goes through its steps, #2 was through before.
    let mut world = World::new("land-signed-out", vec![issue(1), with_pr(2)]);
    world.on();
    world.went_through(2);
    let signed_out = "GitHub answered 401 Unauthorized: Bad credentials";
    world.github.fail_merges(signed_out);
    world.start().await;
    let waits = |state: &DriverState| {
        let on = state.running.first();
        on.is_some_and(|on| on.issue == 1 && on.now.as_deref() == Some("Waits for GitHub"))
    };
    world.until("#1 to wait", waits).await;
    world.nothing_more().await;
    let state = world.state();
    assert!(state.runs(1) && state.kept.items.is_empty());
    world.github.allow_merges();
    world.until_landed(1).await;
    world.until_landed(2).await;
    assert_eq!(world.state().kept.failures, 0);
}

#[tokio::test]
async fn a_landing_that_fails_again_and_again_holds_up_no_other_issue() {
    let mut world = World::new("land-again", vec![issue(1), with_pr(2), with_pr(3)]);
    world.on();
    world.went_through(2);
    world.went_through(3);
    world
        .github
        .fail_merges("GitHub answered 401 Unauthorized: Bad credentials");
    // So a read of the poller ends during every try to land one of them.
    world.github.slow_reads(Duration::from_millis(50));
    world.start().await;
    world.until_session(1, "implement").await;
    world.github.allow_merges();
    world.until_landed(2).await;
    world.until_landed(3).await;
}

#[tokio::test]
async fn a_merge_whose_answer_got_lost_is_looked_up_and_not_done_again() {
    let mut world = World::new("land-lost", vec![issue(1)]);
    world.github.lose_connection();
    world.run().await;
    let waits = |state: &DriverState| {
        let mut running = state.running.iter();
        running.any(|on| on.now.as_deref() == Some("Waits for GitHub"))
    };
    world.until("it to wait for GitHub", waits).await;
    // The owner's orders do not wait for the landing.
    let order = tokio::time::timeout(Duration::from_secs(5), world.driver().act(run_m1()));
    assert_eq!(order.await.unwrap().unwrap_err().kind, ActErrorKind::Github);
    world.github.go_offline(false);
    world.until_landed(1).await;
    world.until_ready().await;
    assert_eq!(world.merges().len(), 1);
    assert_eq!(world.steps(1).last().unwrap().2, DONE);
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn github_that_goes_away_while_a_session_works_costs_nothing() {
    let mut world = World::new("implement-offline", vec![issue(1)]);
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `milestone/m1`");
        github.go_offline(true);
    });
    world.run().await;
    let waits = |state: &DriverState| {
        let mut running = state.running.iter();
        running.any(|on| on.now.as_deref() == Some("Waits for GitHub"))
    };
    world.until("it to wait for GitHub", waits).await;
    world.github.go_offline(false);
    world.until_landed(1).await;
    assert_eq!(world.calls_for(1).len(), 2, "no session twice");
}

// What is left behind.

/// The run log knows that #1 ran on a branch whose PR the owner merged.
fn merged_by_owner(log: &str, workspace: FakeWorkspace) -> World {
    let mut world = World::new(log, vec![issue(2)]);
    let merged = PullRequest {
        state: PrState::Merged,
        ..pr_of(1, "main")
    };
    world.github.put_pr(merged);
    world.workspace = Arc::new(workspace);
    world.step(1, Step::Ci, None, DONE);
    world
}

fn worktree() -> FakeWorkspace {
    FakeWorkspace::new("C:/w").with_worktree(&branch_of(1))
}

#[tokio::test]
async fn the_worktree_goes_once_the_issue_landed() {
    let mut world = World::new("tree-landed", vec![issue(1)]);
    world.run().await;
    world.until_landed(1).await;
    let gone = || !world.workspace.has_worktree(&branch_of(1));
    world.eventually("the removal", gone).await;
    let removed = (branch_of(1), "h1".to_owned());
    assert_eq!(world.workspace.removed()[0], removed);
}

#[tokio::test]
async fn the_worktree_goes_after_the_owner_merges_also_with_nothing_on() {
    let mut world = merged_by_owner("tree-merged", worktree());
    world.start().await;
    let gone = || !world.workspace.has_worktree(&branch_of(1));
    world.eventually("the removal", gone).await;
    assert!(world.github.writes().is_empty());
}

#[tokio::test]
async fn a_worktree_no_issue_ran_in_is_left_alone() {
    let mut world = merged_by_owner("tree-foreign", worktree().with_worktree("feat/mine"));
    world.github.put_pr(PullRequest {
        state: PrState::Merged,
        head_branch: "feat/mine".to_owned(),
        ..green_pr(102)
    });
    world.start().await;
    let gone = || !world.workspace.has_worktree(&branch_of(1));
    world.eventually("the removal", gone).await;
    world.nothing_more().await;
    assert!(world.workspace.has_worktree("feat/mine"));
}

#[tokio::test]
async fn a_worktree_with_work_in_it_is_kept_and_listed_once() {
    let mut world = merged_by_owner("tree-dirty", worktree().dirty(&branch_of(1)));
    world.start().await;
    world
        .until("the item", |state| !state.kept.items.is_empty())
        .await;
    world.nothing_more().await;
    assert_eq!(
        world.reasons(),
        ["Its worktree has changes that are not committed"]
    );
    assert!(world.workspace.has_worktree(&branch_of(1)));
    world.workspace.clean(&branch_of(1));
    world
        .until("the item to go", |state| state.kept.items.is_empty())
        .await;
    assert!(!world.workspace.has_worktree(&branch_of(1)));
}

#[tokio::test]
async fn a_worktree_that_git_does_not_remove_is_told_once_and_left_alone() {
    let mut world = merged_by_owner("tree-stuck", worktree());
    let why = "Git does not remove its worktree: it is in use";
    world.workspace.set_stuck(Some(why));
    world.start().await;
    world
        .until("the item", |state| !state.kept.items.is_empty())
        .await;
    world.nothing_more().await;
    assert_eq!(world.reasons(), [why]);
    assert_eq!(world.workspace.tries(), 1, "not again at every read");
    // The owner does it by hand.
    world.workspace.delete(&branch_of(1));
    world
        .until("the item to go", |state| state.kept.items.is_empty())
        .await;
}

#[tokio::test]
async fn a_kept_worktree_is_not_told_again_when_another_one_of_its_issue_goes() {
    let two = worktree().dirty(&branch_of(1)).with_worktree("feat/again");
    let mut world = merged_by_owner("tree-two", two);
    world.start().await;
    world
        .until("the item", |state| !state.kept.items.is_empty())
        .await;
    let subject = Subject::Issue(1);
    let kind = TurnKind::WorktreeKept;
    world.act(Act::Dismiss { subject, kind }).await;
    world.step_on("feat/again", 1, Step::Implement, Some("s"), DONE);
    world.restart().await;
    let gone = || !world.workspace.has_worktree("feat/again");
    world.eventually("the removal", gone).await;
    world.nothing_more().await;
    let items = world.state().kept.items;
    let kinds: Vec<_> = items.iter().map(|item| item.kind).collect();
    assert_eq!(kinds, [crate::state::ItemKind::WorktreeSeen]);
}

/// #1 was stopped at work, and its worktree is still there.
async fn stopped(log: &str) -> World {
    let mut world = World::new(log, vec![issue(1), issue(2)]);
    world.until_killed_at(1, "implement");
    world.run().await;
    world.stop_at(1, "implement").await;
    world.nothing_more().await;
    assert!(world.workspace.has_worktree(&branch_of(1)));
    world
}

#[tokio::test]
async fn the_worktree_of_an_issue_that_was_closed_without_work_goes() {
    let world = stopped("tree-dropped").await;
    // Not planned, the owner says on GitHub.
    world.github.edit(1, |issue| issue.open = false);
    let gone = || !world.workspace.has_worktree(&branch_of(1));
    world.eventually("the removal", gone).await;
    // With #2 landed the milestone was partial until now.
    let nothing = || world.reasons().is_empty();
    world.eventually("nothing to need the owner", nothing).await;
}

#[tokio::test]
async fn the_worktree_of_an_issue_that_was_closed_with_work_is_kept_and_listed() {
    let world = stopped("tree-dropped-work").await;
    world.workspace.commit(&branch_of(1));
    world.github.edit(1, |issue| issue.open = false);
    // The item of the stop is there already.
    let told = |state: &DriverState| state.kept.item(1, ItemKind::WorktreeKept).is_some();
    world.until("the item", told).await;
    world.nothing_more().await;
    let items = world.state().kept.items;
    let of_it: Vec<_> = items.iter().filter(|item| item.issue == 1).collect();
    assert_eq!(of_it.len(), 1);
    assert_eq!(of_it[0].reason, "Its branch has commits");
    assert!(world.workspace.has_worktree(&branch_of(1)));
}

#[tokio::test]
async fn a_kept_worktree_is_settled_for_every_issue_the_pr_closed() {
    let mut world = merged_by_owner("tree-twins", worktree().dirty(&branch_of(1)));
    world.step_on(&branch_of(1), 3, Step::Ci, None, DONE);
    world.start().await;
    world
        .until("both items", |state| state.kept.items.len() == 2)
        .await;
    world.workspace.clean(&branch_of(1));
    world
        .until("both to go", |state| state.kept.items.is_empty())
        .await;
}

#[tokio::test]
async fn a_branch_name_used_again_gets_its_own_worktree_removed() {
    // #1's PR merged long ago from the branch that #2's PR has now.
    let mut world = merged_by_owner("tree-name-again", worktree());
    world.step_on(&branch_of(1), 2, Step::Ci, None, DONE);
    world.github.edit(2, |issue| {
        issue.assignees = vec![OWNER.to_owned()];
        issue.pull_requests = vec![PullRequest {
            head_branch: branch_of(1),
            ..pr_of(2, "main")
        }];
    });
    world.start().await;
    world.nothing_more().await;
    assert!(world.workspace.has_worktree(&branch_of(1)), "it is #2's");
    world.github.merged(102);
    let gone = || !world.workspace.has_worktree(&branch_of(1));
    world.eventually("the removal", gone).await;
    let removed = [(branch_of(1), "h2".to_owned())];
    assert_eq!(world.workspace.removed(), removed);
}

#[tokio::test]
async fn an_open_issue_keeps_the_worktree_of_its_branch() {
    // #2 works on a branch with the same name as #1's, whose PR merged long ago.
    let mut world = merged_by_owner("tree-again", worktree());
    world.step_on(&branch_of(1), 2, Step::Implement, Some("s"), DONE);
    world.start().await;
    world.nothing_more().await;
    assert!(world.workspace.has_worktree(&branch_of(1)), "it is #2's");
    world.github.edit(2, |issue| issue.open = false);
    let gone = || !world.workspace.has_worktree(&branch_of(1));
    world.eventually("the removal", gone).await;
}

#[tokio::test]
async fn a_full_drive_starts_no_new_issue_until_there_is_space() {
    let mut world = World::new("issue-full-drive", vec![issue(1)]);
    world.workspace.set_full(true);
    world.run().await;
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 0);
    assert_eq!(world.workspace.calls(), []);
    world.workspace.set_full(false);
    world.until_landed(1).await;
}
