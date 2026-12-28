//! What the owner does with an issue: answers, words to its session, a run by itself.

use super::*;
use crate::github::MergeState;
use crate::picker::Busy;
use crate::pipeline::handle::MAX_REPLY;
use crate::state::{STOPPED_BY_OWNER, STOPPED_WITH_QUESTION};

/// What a session is told of the owner's words.
fn told(words: &str) -> String {
    format!("\n\n{MESSAGE_INTRO}\n\n{words}")
}

/// The driver after the session of #1 asked something.
async fn asked(log: &str) -> World {
    let mut world = World::new(log, vec![issue(1)]);
    world.asks(1);
    world.run().await;
    world.until_ended(1, Outcome::Stopped).await;
    world
}

/// The driver with #1, whose PR waits for the owner after its review session.
async fn waiting(log: &str) -> World {
    let mut world = World::new(log, vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    world.github.edit_pr(101, |pr| pr.unresolved_threads = 1);
    world.start().await;
    world
        .until("the item", |state| !state.kept.items.is_empty())
        .await;
    world
}

impl World {
    async fn until_talks(&self, issue: u64, on: bool) {
        let talks = |state: &DriverState| state.talk(issue).is_some() == on;
        self.until("the talk", talks).await;
    }

    /// The last session of an issue's step.
    fn last_call(&self, issue: u64, step: &str) -> Call {
        self.calls_of(issue, step).pop().expect("a session")
    }
}

// The owner continues an issue.

#[tokio::test]
async fn an_answered_question_goes_on_in_its_session() {
    let world = asked("answer").await;
    world.act(go_on(1)).await;
    assert!(world.reasons().is_empty());
    world.until_landed(1).await;
    let call = world.last_call(1, "implement");
    assert_eq!(call.resume.as_deref(), Some("implement-1"));
    assert_eq!(call.prompt, ANSWERED_PROMPT);
    assert!(world.github.issue(1).labels.is_empty());
}

#[tokio::test]
async fn an_answer_goes_to_the_session_that_asked_and_not_on_github() {
    let world = asked("answer-words").await;
    for bad in [" \n ".to_owned(), "x".repeat(MAX_REPLY + 1)] {
        world.refuses(say_to(1, &bad)).await;
    }
    world
        .refuses(go_on_with(1, &"x".repeat(MAX_REPLY + 1)))
        .await;
    let comments = world.github.issue(1).comment_count;
    world.act(go_on_with(1, " Blue, please. ")).await;
    world.until_landed(1).await;
    let call = world.last_call(1, "implement");
    assert_eq!(
        call.prompt,
        format!("{ANSWERED_PROMPT}{}", told("Blue, please."))
    );
    assert_eq!(call.says, ["Blue, please."]);
    let review = world.last_call(1, "review");
    assert!(!review.prompt.contains("Blue"), "one session gets it");
    assert_eq!(world.github.issue(1).comment_count, comments);
}

/// The driver after the owner's answer to #1 was stored and GitHub refused the hand-back.
async fn half_answered(log: &str) -> World {
    let world = asked(log).await;
    world.github.fail_hand_backs(Some("502"));
    let act = go_on_with(1, "Green");
    let error = world.driver().act(act).await.unwrap_err();
    assert_eq!(error.kind, ActErrorKind::Github);
    assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION], "still open");
    world.github.fail_hand_backs(None);
    world
}

#[tokio::test]
async fn an_answer_whose_hand_back_failed_is_replaced_by_the_next() {
    let world = half_answered("answer-again").await;
    world.act(go_on_with(1, "Blue")).await;
    world.until_landed(1).await;
    let prompt = world.last_call(1, "implement").prompt;
    assert_eq!(prompt, format!("{ANSWERED_PROMPT}{}", told("Blue")));
}

#[tokio::test]
async fn an_answer_is_kept_when_only_half_of_its_hand_back_worked() {
    let world = half_answered("answer-half").await;
    // GitHub did it after all, or the owner does it there.
    world.github.edit(1, |issue| issue.labels.clear());
    world.until_landed(1).await;
    let prompt = world.last_call(1, "implement").prompt;
    assert_eq!(prompt, format!("{ANSWERED_PROMPT}{}", told("Green")));
}

#[tokio::test]
async fn the_same_answer_twice_at_once_counts_once() {
    let world = asked("answer-twice").await;
    let act = || world.driver().act(go_on_with(1, "This"));
    let (first, second) = tokio::join!(act(), act());
    assert!(first.is_ok() != second.is_ok(), "{first:?} {second:?}");
    world.until_landed(1).await;
    assert_eq!(world.last_call(1, "implement").says, ["This"]);
}

#[tokio::test]
async fn an_answer_goes_through_when_the_window_that_sent_it_goes_away() {
    let world = asked("answer-cut").await;
    {
        let mut answer = std::pin::pin!(world.driver().act(go_on_with(1, "This one")));
        let once = std::future::poll_fn(|cx| std::task::Poll::Ready(answer.as_mut().poll(cx)));
        assert!(once.await.is_pending());
    }
    world.until_landed(1).await;
    assert!(world.last_call(1, "implement").prompt.ends_with("This one"));
}

#[tokio::test]
async fn an_answer_on_github_works_as_well() {
    let world = asked("answer-github").await;
    world.github.edit(1, |issue| {
        issue.labels.clear();
        issue.comment_count += 1;
        issue.comment_authors.push(OWNER.to_owned());
    });
    world.until_landed(1).await;
    assert_eq!(world.last_call(1, "implement").prompt, ANSWERED_PROMPT);
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn a_session_claude_no_longer_has_starts_afresh() {
    let world = asked("answer-no-session").await;
    let gone = "No conversation found with session ID: implement-1";
    world.say(1, "implement", Script::Silent(failed(None, gone)));
    world.act(go_on_with(1, "Blue")).await;
    world.until_landed(1).await;
    let calls = world.calls_of(1, "implement");
    assert_eq!(calls[1].resume.as_deref(), Some("implement-1"));
    assert_eq!(calls[2].resume, None);
    assert!(
        calls[2]
            .prompt
            .starts_with("/afterhours:implement 1 auto\n")
    );
    assert!(calls[2].prompt.ends_with("Blue"));
    assert_eq!(calls[2].transcript, calls[1].transcript);
    assert!(calls[2].says.is_empty(), "the transcript has it already");
}

#[tokio::test]
async fn a_stopped_session_goes_on_after_the_hand_back() {
    let mut world = World::new("back-stopped", vec![issue(1)]);
    world.until_killed_at(1, "implement");
    world.run().await;
    world.stop_at(1, "implement").await;
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 1);
    world.act(go_on(1)).await;
    world.until_landed(1).await;
    let call = world.last_call(1, "implement");
    assert_eq!(call.resume.as_deref(), Some("s-implement"));
    assert_eq!(call.prompt, STOPPED_PROMPT);
    assert_eq!(world.assignees(1), [OWNER]);
}

#[tokio::test]
async fn a_hand_back_right_after_a_stop_waits_for_the_session_to_end() {
    let mut world = World::new("back-at-once", vec![issue(1)]);
    world.until_killed_at(1, "implement");
    world.run().await;
    world.until_session(1, "implement").await;
    world.act(Act::Stop { issue: 1 }).await;
    world.act(go_on(1)).await;
    assert!(world.reasons().is_empty());
    world.until_landed(1).await;
    let call = world.last_call(1, "implement");
    assert_eq!(call.resume.as_deref(), Some("s-implement"));
}

#[tokio::test]
async fn a_stopped_review_goes_on_before_its_pr_can_land() {
    let mut world = World::new("back-review", vec![issue(1)]);
    world.until_killed_at(1, "review");
    world.run().await;
    world.stop_at(1, "review").await;
    assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
    world.nothing_more().await;
    assert_eq!(world.merges(), [], "never unreviewed");
    // The owner may also take themselves off on GitHub.
    world.github.edit(1, |issue| issue.assignees.clear());
    world.until_landed(1).await;
    let calls = world.calls_of(1, "review");
    assert_eq!(calls[1].resume.as_deref(), Some("s-review"));
    assert_eq!(calls[1].prompt, STOPPED_PROMPT);
    assert_eq!(calls[1].transcript, transcript(1, "review-2.jsonl"));
    assert_eq!(world.count(1, "implement"), 1);
    assert_eq!(world.github.assigned(), [1], "the driver claims it again");
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn a_failed_issue_starts_again_and_knows_that_it_did() {
    let mut world = World::new("back-failed", vec![issue(1)]);
    world.gives_up(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    world.act(go_on(1)).await;
    world.until_landed(1).await;
    let call = world.last_call(1, "implement");
    assert_eq!(call.resume, None);
    assert!(call.prompt.contains(AGAIN_NOTE), "{}", call.prompt);
    for setup in &world.workspace.calls()[..2] {
        assert_eq!(setup.1, branch_of(1), "the same branch");
    }
}

#[tokio::test]
async fn a_waiting_pr_is_reviewed_again_with_the_owners_comments() {
    let world = waiting("back-waiting").await;
    let github = Arc::clone(&world.github);
    world.does(1, "review", move |_| {
        github.edit_pr(101, |pr| pr.unresolved_threads = 0);
    });
    world.act(go_on_with(1, "Rename it")).await;
    world.until_session(1, "review").await;
    let prompt = world.last_call(1, "review").prompt;
    let expected = format!(
        "/afterhours:review 101\n\n{HANDED_BACK_NOTE}\n\n{NO_SKILL_NOTE}{}",
        told("Rename it")
    );
    assert_eq!(prompt, expected);
    world.until_landed(1).await;
}

#[tokio::test]
async fn words_for_a_pr_that_is_just_landing_reach_a_session_or_are_refused() {
    // They come before, during and after the read that lets the PR land.
    for wait in [0, 30, 60, 90, 120, 150] {
        let world = waiting(&format!("back-landing-{wait}")).await;
        world.github.slow_reads(Duration::from_millis(50));
        world.github.edit_pr(101, |pr| pr.unresolved_threads = 0);
        tokio::time::sleep(Duration::from_millis(wait)).await;
        let act = go_on_with(1, "Rename it");
        let taken = world.driver().act(act).await;
        world.until_landed(1).await;
        let told = world.calls_of(1, "review").pop().map(|call| call.says);
        match taken {
            Ok(()) => assert_eq!(told, Some(vec!["Rename it".to_owned()]), "after {wait}"),
            Err(error) => {
                assert!(error.text.contains("has landed"), "{error:?}");
                assert_eq!(told, None);
            }
        }
    }
}

#[tokio::test]
async fn a_pr_does_not_land_when_its_new_round_ends_before_the_review() {
    let mut world = World::new("back-no-review", vec![with_pr(1)]);
    world.workspace = Arc::new(FakeWorkspace::failing("no space left"));
    world.on();
    world.went_through(1);
    world.github.edit(1, |issue| issue.assignees.clear());
    world.start().await;
    world.until_ended(1, Outcome::Failed).await;
    assert_eq!(world.steps(1).last().unwrap().0, Step::Review);
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn a_stopped_fix_ci_session_goes_on_after_the_hand_back() {
    let mut world = World::new("back-fix-ci", vec![with_pr(1)]);
    world.on();
    world.step(1, Step::Ci, Some("s-fix"), Some(Outcome::Killed));
    world.github.edit(1, |issue| issue.assignees.clear());
    world.start().await;
    world.until_landed(1).await;
    let call = world.last_call(1, "ci");
    assert_eq!(call.resume.as_deref(), Some("s-fix"));
    assert_eq!(call.prompt, STOPPED_PROMPT);
}

#[tokio::test]
async fn a_pr_stopped_at_its_checks_lands_only_after_a_review_read_the_comments() {
    for (log, session, outcome) in [
        ("back-ci-killed", None, Outcome::Killed),
        ("back-ci-failed", Some("s-fix"), Outcome::Failed),
    ] {
        let mut world = World::new(log, vec![with_pr(1)]);
        world.on();
        world.step(1, Step::Review, Some("s"), DONE);
        world.step(1, Step::Ci, session, Some(outcome));
        world.github.edit(1, |issue| issue.assignees.clear());
        world.start().await;
        world.until_landed(1).await;
        let expected = format!("/afterhours:review 101\n\n{HANDED_BACK_NOTE}\n\n{NO_SKILL_NOTE}");
        assert_eq!(world.last_call(1, "review").prompt, expected);
    }
}

#[tokio::test]
async fn an_issue_goes_on_with_its_milestone_off_too() {
    let world = asked("back-off").await;
    let pause = Act::Pause {
        milestone: "M1".to_owned(),
    };
    world.act(pause).await;
    world.act(go_on(1)).await;
    world.until_landed(1).await;
    assert!(world.state().kept.is_on(&m1()), "its milestone goes on");
}

#[tokio::test]
async fn a_decision_goes_to_the_first_session_of_the_issue() {
    let mut open = issue(1);
    open.labels = vec![NEEDS_DESIGN.to_owned()];
    let mut world = World::new("back-decision", vec![open]);
    world.run().await;
    world.nothing_more().await;
    assert!(world.calls().is_empty(), "it needs the decision first");
    world.act(go_on_with(1, "Take the second way")).await;
    world.until_landed(1).await;
    let first = &world.calls()[0];
    assert_eq!(first.resume, None);
    let start = "/afterhours:implement 1 auto\n";
    assert!(first.prompt.starts_with(start), "{}", first.prompt);
    assert!(first.prompt.ends_with(&told("Take the second way")));
}

/// The page only says that the issue can run then.
#[tokio::test]
async fn a_decision_starts_nothing_that_is_switched_off() {
    let undecided = |number| Issue {
        labels: vec![NEEDS_DESIGN.to_owned()],
        ..issue(number)
    };
    let alone = Issue {
        milestone: None,
        ..undecided(4)
    };
    let issues = vec![landed(1), undecided(2), issue(3), alone];
    let mut world = World::new("back-decision-off", issues);
    world.keep(|kept| {
        kept.entries[0].on = false;
        kept.run_state = RunState::Idle;
    });
    world.went_through(1);
    world.start().await;
    for number in [2, 4] {
        world.act(go_on_with(number, "Blue")).await;
        assert!(world.github.issue(number).labels.is_empty());
    }
    world.nothing_more().await;
    assert_eq!(world.prompts(), [""; 0]);
    assert_eq!(world.state().kept.on().count(), 0);
    assert_eq!(world.state().kept.run_state, RunState::Idle);
    // The words wait for the owner's Run.
    world.act(Act::RunIssue { issue: 4 }).await;
    world.until_session(4, "implement").await;
    let first = &world.calls_of(4, "implement")[0];
    assert!(first.prompt.ends_with(&told("Blue")), "{}", first.prompt);
}

#[tokio::test]
async fn an_issue_without_a_milestone_that_is_off_goes_on_by_itself() {
    let mut alone = with_pr(1);
    alone.milestone = None;
    alone.pull_requests[0].base_branch = "main".to_owned();
    let mut world = World::new("back-loose", vec![alone]);
    world.step(1, Step::Review, Some("s-review"), Some(Outcome::Failed));
    world.start().await;
    world.act(go_on(1)).await;
    world.until_session(1, "review").await;
    world.until_ended(1, Outcome::Done).await;
    assert!(world.state().kept.is_on(&Entry::Issue(1)));
    assert!(world.github.writes().is_empty(), "its merge is the owner's");
}

#[tokio::test]
async fn what_cannot_go_on_says_why() {
    let mut world = World::new("back-refused", vec![issue(1), issue(2), landed(3)]);
    world.until_killed_at(1, "implement");
    world.run().await;
    world.until_session(1, "implement").await;
    assert_eq!(world.refuses(go_on(1)).await, "#1 runs already.");
    for number in [3, 99] {
        let why = world.refuses(go_on(number)).await;
        assert!(why.contains(&format!("#{number}")), "{why}");
    }
    let kept = world.store.load().unwrap();
    assert_eq!(kept, world.state().kept, "and writes nothing");
    let handled = world.refuses(Act::StopNow).await;
    assert_eq!(handled, "The driver does not do this: the app does.");
}

#[tokio::test]
async fn a_stop_ends_an_issue_that_still_gets_its_worktree() {
    let mut world = World::new("stop-setup", vec![issue(1)]);
    world.workspace.never_ready();
    world.run().await;
    world.until("it to run", |state| state.runs(1)).await;
    world.act(Act::Stop { issue: 1 }).await;
    world.until_ended(1, Outcome::Killed).await;
    assert_eq!(world.reasons(), [STOPPED_BY_OWNER]);
    assert_eq!(world.assignees(1), [OWNER]);
    assert!(world.calls().is_empty());
}

#[tokio::test]
async fn a_stop_during_the_checks_is_never_landed_over() {
    let mut world = World::new("stop-ci", vec![issue(1)]);
    world.github.run_checks(None);
    world.run().await;
    world.until_ci(1).await;
    world.act(Act::Stop { issue: 1 }).await;
    world.until_ended(1, Outcome::Killed).await;
    world.github.run_checks(Some(CiStatus::Success));
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn a_stop_while_github_makes_up_its_mind_is_never_landed_over() {
    let mut world = World::new("stop-undecided", vec![issue(1)]);
    world.config.interval = Duration::from_millis(200);
    world.does(1, "review", |github| {
        github.edit_pr(101, |pr| pr.merge_state = MergeState::Unknown);
    });
    world.run().await;
    world
        .until("the landing to wait", |state| {
            let mut running = state.running.iter();
            running.any(|on| on.now.as_deref() == Some("Waits for GitHub"))
        })
        .await;
    world.act(Act::Stop { issue: 1 }).await;
    world.until_ended(1, Outcome::Killed).await;
    world
        .github
        .edit_pr(101, |pr| pr.merge_state = MergeState::Clean);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(world.merges(), []);
    let killed = |on: &&(Step, u32, Option<Outcome>)| on.2 == Some(Outcome::Killed);
    assert_eq!(world.steps(1).iter().filter(killed).count(), 1);
}

// Words to a session.

#[tokio::test]
async fn a_running_session_gets_the_owners_words_and_goes_on() {
    let mut world = World::new("words-live", vec![issue(1)]);
    world.say(1, "implement", Script::UntilTold(completed("s")));
    world.run().await;
    world.until_session(1, "implement").await;
    world.refuses(Act::OpenTerminal { issue: 1 }).await;
    world.act(say_to(1, " Use tabs ")).await;
    let heard = || !world.runner.told().is_empty();
    world.eventually("the end of the turn", heard).await;
    assert_eq!(world.runner.told(), [format!("{LIVE_INTRO}\n\nUse tabs")]);
    assert!(world.state().talks.is_empty(), "its own run");
}

#[tokio::test]
async fn an_issue_that_waits_for_ci_has_no_session_to_talk_to() {
    let mut world = World::new("words-ci", vec![issue(1)]);
    world.github.run_checks(None);
    world.run().await;
    world.until_ci(1).await;
    let refused = world.refuses(say_to(1, "hi")).await;
    assert!(refused.contains("waits for its checks"), "{refused}");
}

#[tokio::test]
async fn a_message_a_cut_off_session_did_not_read_goes_to_the_next() {
    let mut world = World::new("words-cut-off", vec![issue(1)]);
    let resets_at = Some(now_unix() + 3600);
    let limit = ends("s", End::UsageLimit { resets_at });
    world.say(1, "implement", Script::UntilTold(limit));
    world.say(1, "implement", Script::UntilTold(ends("s", End::Killed)));
    world.run().await;
    world.until_session(1, "implement").await;
    world.act(say_to(1, "Use A")).await;
    world.until_waits(1, "Waits for Claude's limit").await;
    world.machine.try_anew();
    world.until_sessions(1, "implement", 2).await;
    let prompt = || world.last_call(1, "implement").prompt;
    assert_eq!(prompt(), format!("{LIMIT_RESET_PROMPT}{}", told("Use A")));
    world.act(say_to(1, "And B")).await;
    world.until_ended(1, Outcome::Killed).await;
    world.act(go_on(1)).await;
    world.until_sessions(1, "implement", 3).await;
    assert_eq!(prompt(), format!("{STOPPED_PROMPT}{}", told("And B")));
}

#[tokio::test]
async fn a_talk_answers_only_then_continue_goes_on_in_that_session() {
    let world = asked("talk").await;
    // Talking needs nothing that is on.
    world.act(Act::PauseProject).await;
    world.say(1, "talk", Script::UntilTold(completed("implement-1")));
    world.act(say_to(1, "What does B break?")).await;
    world.until_session(1, "talk").await;
    let call = world.last_call(1, "talk");
    assert_eq!(call.resume.as_deref(), Some("implement-1"));
    assert_eq!(call.prompt, format!("{TALK_INTRO}\n\nWhat does B break?"));
    assert_eq!(call.cwd, PathBuf::from("C:/w/issue-1-issue-1"));
    assert_eq!(call.transcript, transcript(1, "implement-1.jsonl"));
    assert_eq!(call.contract, None, "a talk may end at any time");
    let talk = world.state().talks[0].clone();
    assert_eq!(talk.transcript, "implement-1.jsonl");

    // Nothing else happens to the issue, and the next message joins the talk.
    let refused = world.refuses(go_on_with(1, "Go")).await;
    assert!(refused.contains("still answers"), "{refused}");
    world.act(say_to(1, "And A?")).await;
    world.until_talks(1, false).await;
    assert_eq!(world.runner.told(), [format!("{TALK_INTRO}\n\nAnd A?")]);
    assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION], "still open");
    assert_eq!(world.steps(1).len(), 1, "a talk is no step");

    world.act(go_on(1)).await;
    world.act(Act::ResumeProject).await;
    world.until_landed(1).await;
    let on = world.last_call(1, "implement");
    assert_eq!(on.resume.as_deref(), Some("implement-1"));
    assert_eq!(on.prompt, TALKED_PROMPT);
    assert!(on.contract.is_some(), "that is its work again");
    assert_eq!(world.last_call(1, "review").resume, None, "that is fresh");
}

/// The owner bought more, or signed in to another account.
#[tokio::test]
async fn an_answer_to_the_owner_shows_that_the_usage_limit_is_over() {
    let world = asked("talk-limit").await;
    let limited = || world.machine.claude().limited_until.is_some();
    world.machine.limited(now_unix() + 5 * 24 * 3600);
    // Claude says nothing yet.
    let silent = Script::Silent(failed(Some("implement-1"), "exit code 1"));
    world.say(1, "talk", silent);
    world.act(say_to(1, "Go on?")).await;
    world.until_talks(1, false).await;
    assert!(limited());
    world.act(say_to(1, "And now?")).await;
    world.until_talks(1, false).await;
    assert!(!limited());
    world.act(go_on(1)).await;
    world.until_landed(1).await;
}

#[tokio::test]
async fn after_a_talk_a_waiting_pr_goes_on_in_the_session_that_knows() {
    let world = waiting("talk-pr").await;
    world.say(1, "talk", Script::Outcome(completed("s-review")));
    world.act(say_to(1, "Why this way?")).await;
    world.until_talks(1, false).await;
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 1, "it waits for the owner still");
    world.act(go_on(1)).await;
    world.until_session(1, "review").await;
    let on = world.last_call(1, "review");
    assert_eq!(on.resume.as_deref(), Some("s-review"));
    assert!(on.prompt.starts_with("/afterhours:review 101\n"));
    assert!(on.prompt.ends_with(TALKED_NOTE));
}

#[tokio::test]
async fn the_owner_talks_to_the_session_that_finished_a_milestone() {
    let mut world = World::new("talk-round", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.say(50, "talk", until_killed("s-finish"));
    world.act(say_to(50, "What is in it?")).await;
    world.until_session(50, "talk").await;
    assert_eq!(
        world.last_call(50, "talk").resume.as_deref(),
        Some("s-finish")
    );
    // The owner may merge meanwhile: a talk is no work on the PR.
    world.act(merge_at(50, "r1")).await;
    world.act(Act::Stop { issue: 50 }).await;
    world.until_talks(50, false).await;
}

#[tokio::test]
async fn a_stop_ends_the_answer_and_leaves_the_rest() {
    let world = asked("talk-stop").await;
    world.until_killed_at(1, "talk");
    world.act(say_to(1, "hi")).await;
    world.until_session(1, "talk").await;
    world.act(Act::Stop { issue: 1 }).await;
    world.until_talks(1, false).await;
    assert_eq!(world.reasons(), [STOPPED_WITH_QUESTION]);
}

#[tokio::test]
async fn an_issue_waits_while_its_session_is_open_in_a_terminal() {
    let world = asked("talk-terminal").await;
    let open = Act::OpenTerminal { issue: 1 };
    world.act(open.clone()).await;
    let opened = || !world.runner.terminals().is_empty();
    world.eventually("the window", opened).await;
    let (session, cwd) = world.runner.terminals().remove(0);
    assert_eq!(session, "implement-1");
    assert_eq!(cwd, PathBuf::from("C:/w/issue-1-issue-1"));
    assert!(world.state().talks[0].terminal);
    for act in [go_on(1), say_to(1, "hi"), open, Act::Stop { issue: 1 }] {
        let reason = world.refuses(act).await;
        assert!(reason.contains("close that window"), "{reason}");
    }
    world.runner.close_terminal();
    world.until_talks(1, false).await;
    world.act(go_on(1)).await;
    world.until_sessions(1, "implement", 2).await;
    assert_eq!(world.last_call(1, "implement").prompt, TALKED_PROMPT);
}

#[tokio::test]
async fn nobody_talks_to_a_session_that_cannot_go_on() {
    let world = asked("talk-gone").await;
    world.runner.lose_worktrees();
    let gone = world.refuses(say_to(1, "hi")).await;
    assert!(gone.contains("the worktree is gone"), "{gone}");
    assert!(world.state().talks.is_empty());
    let last = world.log().last_steps().unwrap();
    assert_eq!(last[&1].talked_to, None);
    assert!(!world.is_busy(1));

    let mut world = World::new("talk-none", vec![issue(1)]);
    world.start().await;
    let none = world.refuses(say_to(1, "hi")).await;
    assert_eq!(none, "No session has worked on #1 yet.");
    assert!(!world.is_busy(1), "it can still start");
}

#[test]
fn the_worker_takes_no_issue_while_it_is_handed_back() {
    let shared = Arc::new(Shared::default());
    let busy = |number, talking| Busy {
        number,
        entry: m1(),
        own: false,
        landing: false,
        talking,
    };
    let held = shared.hold_back(1).unwrap();
    assert!(shared.hold_back(1).is_none(), "once at a time");
    assert!(!shared.take(busy(1, false)));
    assert!(shared.take(busy(2, false)));
    assert!(shared.hold_back(2).is_none(), "it runs");
    drop(held);
    assert!(shared.take(busy(1, true)));
    assert!(!shared.take(busy(1, false)), "the owner talks to it");
    assert!(shared.hold_back(1).is_none());
    assert_eq!(shared.busy().len(), 2, "nothing lands or removes it");
    shared.leave(1);
    assert!(shared.take(busy(1, false)));
}

// One issue by itself.

#[tokio::test]
async fn an_issue_by_itself_ends_ready_and_waits_for_the_owners_merge() {
    let mut world = World::new("single", vec![issue(1), issue(2)]);
    world.start().await;
    world.act(Act::RunIssue { issue: 1 }).await;
    world.until_ended(1, Outcome::Done).await;
    assert_eq!(world.workspace.calls()[0].2, "origin/main");
    assert_eq!(world.github.pr(101).base_branch, "main");
    world.nothing_more().await;
    assert!(
        world.github.writes().is_empty(),
        "nothing lands in main by itself"
    );
    assert_eq!(world.count(2, "implement"), 0);
    assert!(world.reasons().is_empty());
    assert_eq!(world.count(1, "review"), 1);

    world.act(merge_at(101, "h1")).await;
    world
        .until("it to be over", |state| state.kept.entries.is_empty())
        .await;
    assert_eq!(world.merges(), [(101, "h1".to_owned())]);
    let gone = || !world.workspace.has_worktree(&branch_of(1));
    world.eventually("its worktree to go", gone).await;
}

#[tokio::test]
async fn an_issue_without_a_milestone_can_run() {
    let mut world = World::new("single-loose", vec![issue(1)]);
    world.github.edit(1, |issue| issue.milestone = None);
    world.start().await;
    world.act(Act::RunIssue { issue: 1 }).await;
    world.until_ended(1, Outcome::Done).await;
    // The owner wants something else first.
    world.act(go_on_with(1, "Smaller")).await;
    world.until_sessions(1, "review", 2).await;
    world.until_ended(1, Outcome::Done).await;
    assert_eq!(world.github.pr(101).base_branch, "main");
}

#[tokio::test]
async fn a_comment_by_someone_else_is_known_before_the_owners_merge() {
    let alice = || vec!["alice".to_owned()];
    let mut world = World::new("single-comment", vec![issue(1), issue(2)]);
    world.does(1, "review", move |github| {
        github.edit_pr(101, |pr| pr.comment_authors = alice());
    });
    world.does(2, "review", move |github| {
        github.edit(2, |issue| {
            issue.comment_authors = alice();
            issue.comment_count = 1;
        });
    });
    world.start().await;
    for (number, says) in [
        (1, "alice commented."),
        (2, "alice commented on the issue."),
    ] {
        world.act(Act::RunIssue { issue: number }).await;
        world.until_ended(number, Outcome::Done).await;
        let (pr, head) = (100 + number, format!("h{number}"));
        let merge = merge_at(pr, &head);
        let asked = world.driver().act(merge).await.unwrap_err();
        assert_eq!(asked.kind, ActErrorKind::Confirm);
        assert_eq!(asked.text, says);
        assert!(!world.merges().contains(&(pr, head.clone())));
        let anyway = Act::Merge {
            pr,
            head: head.clone(),
            anyway: true,
        };
        world.act(anyway).await;
        assert!(world.merges().contains(&(pr, head)), "they have read it");
    }
}

/// The project's own implement prompt may have PRs opened as drafts.
#[tokio::test]
async fn an_issue_by_itself_whose_pr_is_a_draft_ends_as_the_owners_turn() {
    let mut world = World::new("single-draft", vec![issue(1)]);
    let draft = |github: &FakeGithub, on: bool| {
        github.edit_pr(101, |pr| {
            pr.draft = on;
            pr.merge_state = match on {
                true => MergeState::Draft,
                false => MergeState::Clean,
            };
        });
    };
    world.does(1, "review", move |github| draft(github, true));
    world.start().await;
    world.act(Act::RunIssue { issue: 1 }).await;
    world.until_ended(1, Outcome::Done).await;
    world.nothing_more().await;
    assert_eq!(world.reasons(), ["Its PR is a draft"]);
    assert_eq!(world.state().kept.items[0].kind, ItemKind::Look);
    assert_eq!(world.state().kept.failures, 0);
    // The owner marks it ready on GitHub.
    draft(&world.github, false);
    let settled = |state: &DriverState| state.kept.items.is_empty();
    world
        .until("the merge to be all that is left", settled)
        .await;
    world.nothing_more().await;
    assert_eq!(world.merges(), [], "which is the owner's");
}

#[tokio::test]
async fn an_issue_that_waits_for_its_place_can_be_taken_back() {
    let mut world = World::new("single-back", vec![issue(1), issue(2)]);
    world.until_killed_at(1, "implement");
    world.start().await;
    for number in [1, 2] {
        world.act(Act::RunIssue { issue: number }).await;
    }
    world.until_session(1, "implement").await;
    world.act(Act::Stop { issue: 2 }).await;
    world.act(Act::Stop { issue: 1 }).await;
    world.until_ended(1, Outcome::Killed).await;
    world.nothing_more().await;
    assert_eq!(world.count(2, "implement"), 0);
    assert!(!world.state().kept.singles().contains(&2));
    assert_eq!(world.reasons(), [STOPPED_BY_OWNER], "#2 never ran");
}

#[tokio::test]
async fn an_issue_that_cannot_run_by_itself_says_why() {
    let mut design = issue(2);
    design.labels = vec![NEEDS_DESIGN.to_owned()];
    let mut taken = issue(3);
    taken.assignees = vec!["alice".to_owned()];
    let mut foreign = issue(4);
    foreign.author = Some("alice".to_owned());
    let mut world = World::new(
        "single-refused",
        vec![issue(1), design, taken, foreign, issue(5)],
    );
    world.step(5, Step::Implement, Some("s"), Some(Outcome::Failed));
    world.start().await;
    for (number, says) in [
        (2, "#2 needs a decision from you first."),
        (3, "#3 is assigned to alice."),
        (4, "Written by someone else."),
        (5, "#5 ran before: continue it instead."),
        (99, "#99 is not open."),
    ] {
        let why = world.refuses(Act::RunIssue { issue: number }).await;
        assert_eq!(why, says);
    }
    assert!(world.calls().is_empty());
}

/// Switched on, it would wait for something that never comes.
#[tokio::test]
async fn an_issue_runs_by_itself_only_when_what_it_waits_for_does() {
    let after_1 = Issue {
        milestone: None,
        ..blocked(2, 1)
    };
    let mut world = World::new("single-blocked", vec![issue(1), after_1]);
    world.until_killed_at(1, "implement");
    world.start().await;
    let alone = |issue| Act::RunIssue { issue };
    let why = world.refuses(alone(2)).await;
    assert_eq!(why, "#2 waits for #1, which is not switched on.");
    assert!(world.state().kept.singles().is_empty());
    world.act(alone(1)).await;
    world.act(alone(2)).await;
    assert!(world.state().kept.singles().contains(&2));
}

#[tokio::test]
async fn an_issue_the_owner_has_can_be_given_to_afterhours() {
    let mut mine = issue(1);
    mine.assignees = vec![OWNER.to_owned()];
    let mut world = World::new("take", vec![mine]);
    world.run().await;
    world.nothing_more().await;
    assert!(world.calls().is_empty(), "the owner works on it");
    world.act(Act::Take { issue: 1 }).await;
    world.until_landed(1).await;
}

// What needs no more attention.

#[tokio::test]
async fn an_item_can_be_put_aside_and_the_issue_stays_as_it_is() {
    let mut world = World::new("dismiss", vec![issue(1)]);
    world.gives_up(1);
    world.run().await;
    world.until_ended(1, Outcome::Failed).await;
    let gone = world.refuses(dismiss(1, TurnKind::Question)).await;
    assert_eq!(gone, "It is settled already.");
    world.act(dismiss(1, TurnKind::Failed)).await;
    assert!(world.reasons().is_empty());
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 2, "it is not taken again");
    world.refuses(dismiss(1, TurnKind::Merge)).await;
    let round = Act::Dismiss {
        subject: Subject::Milestone("M1".to_owned()),
        kind: TurnKind::Failed,
    };
    world.refuses(round).await;
}

#[test]
fn github_is_read_as_often_as_somebody_waits_for_it() {
    let config = World::new("pace", Vec::new()).config;
    let config = DriverConfig {
        interval: Duration::from_secs(15),
        slow_interval: Duration::from_secs(60),
        idle_interval: Duration::from_secs(300),
        ..config
    };
    let secs = |state: &DriverState, focused| pace(state, focused, &config).as_secs();
    let mut state = DriverState::default();
    assert_eq!((secs(&state, false), secs(&state, true)), (300, 15));
    state.read_error = Some(crate::state::ReadError {
        text: "GitHub is not reachable".to_owned(),
        offline: true,
    });
    assert_eq!(secs(&state, false), 60, "it may be back in a moment");
    state.read_error = None;
    state.kept.entries.push(Switch {
        entry: m1(),
        on: false,
    });
    assert_eq!(secs(&state, false), 300);
    state.kept.entries[0].on = true;
    assert_eq!(secs(&state, false), 60);
    state.running.push(crate::state::Running {
        issue: 1,
        title: String::new(),
        entry: m1(),
        own: false,
        step: Step::Ci,
        since: 0,
        transcript: None,
        now: None,
    });
    assert_eq!(secs(&state, false), 15, "it waits for its checks");
    state.running[0].step = Step::Review;
    state.running[0].transcript = Some("review-1.jsonl".to_owned());
    assert_eq!(secs(&state, false), 60);
}
