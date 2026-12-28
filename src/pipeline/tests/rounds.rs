//! A milestone's way: its branch, what lands there, its own work and its PR.

use super::*;
use crate::changes::{ChangeKind, Commit, FileChange};
use crate::github::{MergeMethod, MergeState, NewPr, closing_numbers};
use crate::state::STOPPED_WITH_QUESTION;
use crate::worktree::{Gate, GateEnd};

/// The round's PR when the driver opened it after #1 landed, with the number the fake gives it.
/// An issue that gets its own PR later must not be #2, whose PR has the same one.
const PR: u64 = 102;

/// The write that merged the default branch into the round's.
fn catch_up() -> Write {
    Write::MergeBranch {
        into: ROUND.to_owned(),
        from: "main".to_owned(),
    }
}

fn deleted(name: &str) -> Write {
    Write::DeleteBranch {
        name: name.to_owned(),
    }
}

impl World {
    fn count_of(&self, write: &Write) -> usize {
        self.wrote(|on| on == write)
    }

    fn branch_head(&self) -> String {
        self.github.branch(ROUND).unwrap().head
    }

    /// Waits until the round that was open is over and nothing of it is left on GitHub.
    async fn until_tidy(&self) {
        self.until("the round to be tidied up", |state| {
            state.kept.rounds.iter().any(|round| round.tidied)
        })
        .await;
    }
}

// The branch.

#[tokio::test]
async fn a_milestone_gets_its_branch_from_the_default_ones_head() {
    let mut world = World::new("round-branch", vec![issue(1)]);
    world.say(1, "implement", until_killed("s"));
    world.run().await;
    let made = Write::CreateBranch {
        name: ROUND.to_owned(),
        commit: "m0".to_owned(),
    };
    assert_eq!(world.github.writes(), [made]);
    // On again after a Pause it goes on in the same one.
    let pause = Act::Pause {
        milestone: "M1".to_owned(),
    };
    world.act(pause).await;
    world.act(run_m1()).await;
    assert_eq!(world.github.writes().len(), 1);
    assert_eq!(world.state().kept.rounds.len(), 1);
    let labels = world.github.labels_created();
    assert_eq!(labels[0].name, NEEDS_DESIGN, "the answers wait on it");
}

/// Every PR that ever merged into a branch comes with it.
#[tokio::test]
async fn no_read_asks_for_the_default_branch() {
    let mut world = World::new("round-asked", vec![issue(1)]);
    world.until_killed_at(1, "implement");
    world.start().await;
    // The round begins at its newest commit all the same.
    world.github.push("main", "m7");
    world.act(run_m1()).await;
    world.until_session(1, "implement").await;
    world.nothing_more().await;
    let made = Write::CreateBranch {
        name: ROUND.to_owned(),
        commit: "m7".to_owned(),
    };
    assert!(world.github.writes().contains(&made));
    let read = world.state().snapshot.unwrap();
    assert_eq!(read.branches.keys().collect::<Vec<_>>(), [ROUND]);
    assert!(
        world.github.asked().iter().all(|name| name != "main"),
        "{:?}",
        world.github.asked()
    );
}

#[tokio::test]
async fn two_clicks_on_run_make_one_branch() {
    let mut world = World::new("round-twice", vec![issue(1)]);
    world.say(1, "implement", until_killed("s"));
    world.start().await;
    let driver = world.driver();
    let (first, second) = tokio::join!(driver.act(run_m1()), driver.act(run_m1()));
    assert_eq!((first, second), (Ok(()), Ok(())));
    assert_eq!(world.github.writes().len(), 1);
}

#[tokio::test]
async fn a_name_that_is_taken_on_github_is_not_used() {
    let mut world = World::new("round-taken", vec![issue(1)]);
    world.github.add_branch(ROUND, "old");
    world.say(1, "implement", until_killed("s"));
    world.run().await;
    assert_eq!(world.round().branch, "milestone/m1-2");
}

#[tokio::test]
async fn a_milestone_that_cannot_run_says_why() {
    let mut world = World::new("round-refused", vec![issue(1)]);
    world.github.set("Empty", Vec::new());
    world
        .github
        .set("M54 Physics", vec![issue_of(2, "M54 Physics")]);
    world.github.put_pr(PullRequest {
        head_branch: "milestone/m54-forces".to_owned(),
        ..green_pr(1042)
    });
    world.start().await;
    assert_eq!(
        world.refuses(run("M54 Physics")).await,
        "#1042 is already open for this milestone, merge or close it first."
    );
    assert_eq!(world.refuses(run("Empty")).await, "It has no open issue.");
    let unknown = world.refuses(run("M9")).await;
    assert_eq!(unknown, "No open milestone is called M9.");
    world.github.edit_repo(|repo| repo.can_push = false);
    assert_eq!(world.refuses(run_m1()).await, "You cannot write to o/r.");
    let alone = Act::RunIssue { issue: 1 };
    assert_eq!(world.refuses(alone).await, "You cannot write to o/r.");
    assert!(world.github.writes().is_empty());
    assert!(world.state().kept.entries.is_empty());
}

#[tokio::test]
async fn a_leftover_pr_of_another_milestone_with_the_same_first_word_is_no_obstacle() {
    let mut world = World::new("round-first-word", Vec::new());
    world
        .github
        .set("Release 1", vec![issue_of(1, "Release 1")]);
    world
        .github
        .set("Release 2", vec![issue_of(2, "Release 2")]);
    world.github.put_pr(PullRequest {
        head_branch: "milestone/release-1".to_owned(),
        ..green_pr(1042)
    });
    world.until_killed_at(2, "implement");
    world.start().await;
    assert_eq!(
        world.refuses(run("Release 1")).await,
        "#1042 is already open for this milestone, merge or close it first."
    );
    world.act(run("Release 2")).await;
    world.until_session(2, "implement").await;
    assert_eq!(world.round().branch, "milestone/release-2");
}

#[tokio::test]
async fn a_milestone_with_something_against_it_asks_before_its_first_round() {
    let mut world = World::new("round-asks", vec![blocked(1, 7), issue(2)]);
    world.github.set("M2", vec![issue_of(7, "M2")]);
    world
        .github
        .describe("M1", "**Waits for:** M2\n\n**Order:** #2");
    world.until_killed_at(2, "implement");
    world.start().await;
    let asked = world.driver().act(run_m1()).await.unwrap_err();
    assert_eq!(asked.kind, ActErrorKind::Confirm);
    assert_eq!(
        asked.text,
        "Before M1 runs:\n\
         #1 waits for #7, which is not switched on.\n\
         Its description waits for M2, which has 1 open issue."
    );
    assert!(world.github.writes().is_empty());
    assert!(world.github.labels_created().is_empty());
    assert!(world.state().kept.entries.is_empty());
    assert!(world.state().kept.rounds.is_empty());

    let anyway = Act::Run {
        milestone: "M1".to_owned(),
        anyway: true,
    };
    world.act(anyway).await;
    assert_eq!(world.round().branch, ROUND);
    world.until_session(2, "implement").await;
    // It has its round: on again after a Pause it asks nothing.
    let pause = Act::Pause {
        milestone: "M1".to_owned(),
    };
    world.act(pause).await;
    world.act(run_m1()).await;
    assert_eq!(world.state().kept.rounds.len(), 1);
}

// Which issue is next.

#[tokio::test]
async fn an_issue_starts_once_its_blocker_landed_and_from_a_branch_that_has_it() {
    let mut world = World::new("round-blocker", vec![issue(1), blocked(2, 1)]).at_once(2);
    world.run().await;
    world.until_landed(2).await;
    let order: Vec<u64> = world.workspace.calls().iter().map(|call| call.0).collect();
    let second = order.iter().position(|issue| *issue == 2).unwrap();
    assert!(order[..second].iter().all(|issue| *issue == 1));
    assert_eq!(world.workspace.calls()[second].2, format!("origin/{ROUND}"));
    assert_eq!(world.merges()[0].0, 101);
}

#[tokio::test]
async fn a_blocker_that_landed_for_another_milestone_still_blocks() {
    let mut world = World::new("round-other-blocker", vec![blocked(2, 1)]);
    world.github.set("M2", vec![issue_of(1, "M2")]);
    world.start().await;
    for milestone in ["M2", "M1"] {
        world.act(run(milestone)).await;
    }
    world.until_landed(1).await;
    world.nothing_more().await;
    assert_eq!(world.count(2, "implement"), 0, "its branch lacks #1");
}

#[tokio::test]
async fn two_issues_of_one_area_never_run_at_once() {
    let of_area = |number| Issue {
        labels: vec!["area/physics".to_owned()],
        ..issue(number)
    };
    let mut world = World::new("round-area", vec![of_area(1), of_area(2), issue(3)]).at_once(3);
    world.say(1, "implement", until_killed("s1"));
    world.say(3, "implement", until_killed("s3"));
    world.run().await;
    world.until_session(3, "implement").await;
    world.nothing_more().await;
    assert_eq!(world.count(2, "implement"), 0);
    world.act(Act::Stop { issue: 1 }).await;
    world.until_session(2, "implement").await;
}

#[tokio::test]
async fn an_issue_starts_once_the_running_one_of_its_area_has_failed() {
    let of_area = |number| Issue {
        labels: vec!["area/physics".to_owned()],
        ..issue(number)
    };
    let mut world = World::new("round-area-failed", vec![of_area(1), of_area(2)]).at_once(2);
    world.leaves(1);
    // It goes on until it is told, which holds #2 back that long.
    world.say(1, "implement", Script::UntilTold(completed("s1")));
    world.until_killed_at(2, "implement");
    world.run().await;
    world.until_sessions(1, "implement", 2).await;
    world.nothing_more().await;
    assert_eq!(world.count(2, "implement"), 0, "#1 still runs");
    world.act(say_to(1, "go on")).await;
    world.until_ended(1, Outcome::Failed).await;
    world.until_session(2, "implement").await;
    assert_eq!(world.assignees(1), [OWNER]);
}

#[tokio::test]
async fn milestones_run_side_by_side() {
    let mut world = World::new("round-both", vec![issue(1), issue(3)]).at_once(2);
    world.github.set("M2", vec![issue_of(2, "M2")]);
    for number in [1, 2, 3] {
        world.say(number, "implement", until_killed("s"));
    }
    // Only one place at first, so M1 begins alone.
    world.machine.set_at_once(1);
    world.run().await;
    world.until_session(1, "implement").await;
    world.act(run("M2")).await;
    world.machine.set_at_once(2);
    world.until_session(2, "implement").await;
    world.nothing_more().await;
    assert_eq!(
        world.count(3, "implement"),
        0,
        "one of each before a second"
    );
}

#[tokio::test]
async fn as_many_sessions_run_as_the_pc_has_places_for() {
    let issues = (1..=4).map(issue).collect();
    let mut world = World::new("round-places", issues).at_once(2);
    for number in 1..=4 {
        world.say(number, "implement", until_killed("s"));
    }
    world.run().await;
    world.until_session(2, "implement").await;
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 2);
    assert_eq!(world.state().running.len(), 2, "no other is under way");
    world.machine.set_at_once(3);
    world.until_session(3, "implement").await;
}

#[tokio::test]
async fn several_projects_prepare_no_more_issues_than_the_pc_has_places() {
    let mut worlds: Vec<World> = ["round-pc-1", "round-pc-2", "round-pc-3"]
        .into_iter()
        .map(|log| World::new(log, vec![issue(1), issue(2)]))
        .collect();
    let machine = worlds[0].machine.clone();
    for world in &mut worlds {
        world.machine = machine.clone();
        world.workspace.never_ready();
        world.run().await;
        world.nothing_more().await;
    }
    let prepared = || {
        let calls = worlds.iter().map(|world| world.workspace.calls().len());
        calls.sum::<usize>()
    };
    assert_eq!(prepared(), 1);
    // One that the owner stops leaves its room to the next.
    worlds[0].act(Act::Stop { issue: 1 }).await;
    let next = || prepared() == 2;
    worlds[0].eventually("the next to begin", next).await;
}

#[tokio::test]
async fn issues_that_wait_for_ci_leave_their_place_but_not_without_end() {
    let issues = (1..=5).map(issue).collect();
    let mut world = World::new("round-ci-places", issues);
    world.github.run_checks(None);
    world.run().await;
    world
        .until("three to wait for CI", |state| {
            let waiting = state.running.iter().filter(|on| on.waits_for_ci());
            waiting.count() == 3
        })
        .await;
    world.nothing_more().await;
    assert_eq!(
        world.state().running.len(),
        3,
        "one place and two beside it"
    );
}

// The default branch moves on.

#[tokio::test]
async fn a_new_issue_starts_from_a_branch_that_has_what_main_got_meanwhile() {
    let mut world = World::new("round-behind", vec![issue(1), blocked(2, 1)]);
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `milestone/m1`");
        github.push("main", "m1");
    });
    let github = Arc::clone(&world.github);
    let (seen, looks) = std::sync::mpsc::channel();
    world.does(2, "implement", move |on| {
        seen.send(github.branch(ROUND).unwrap().behind).unwrap();
        implement(on, 2, "Open the PR against `milestone/m1`");
    });
    world.run().await;
    world.until_landed(2).await;
    assert_eq!(looks.recv().unwrap(), 0);
    assert_eq!(world.count_of(&catch_up()), 1, "once");
}

#[tokio::test]
async fn a_conflict_with_main_is_resolved_before_the_next_issue_starts() {
    let mut world = World::new("round-conflict", vec![issue(1), blocked(3, 1)]);
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `milestone/m1`");
        github.push("main", "m1");
        github.conflict(ROUND, "main", true);
    });
    world.does(PR, "finish", |github| {
        github.conflict(ROUND, "main", false);
        github.edit_branch(ROUND, |branch| branch.behind = 0);
        github.push(ROUND, "resolved");
    });
    world.run().await;
    world.until_landed(3).await;
    let prompts = world.prompts();
    let at = |prompt: &str| prompts.iter().position(|on| on == prompt);
    let own = at(&format!("/afterhours:finish {PR}"));
    assert!(own < at("/afterhours:implement 3 auto"), "{prompts:?}");
    assert_eq!(world.count_of(&catch_up()), 1, "one try per head");
    assert!(world.reasons().is_empty(), "the driver goes on by itself");
}

#[tokio::test]
async fn a_conflict_before_anything_landed_is_the_owners_until_they_settled_it() {
    let mut world = World::new("round-early-conflict", vec![issue(1)]);
    world.on();
    // The owner's own commit in the milestone's branch, and another one in main.
    world.github.push(ROUND, "by-hand");
    world.github.edit_branch(ROUND, |branch| branch.ahead = 1);
    world.github.push("main", "m1");
    world.github.conflict(ROUND, "main", true);
    world.start().await;
    world
        .until("the reason", |state| state.stuck.contains_key("M1"))
        .await;
    let reason = world.state().stuck["M1"].clone();
    assert!(
        reason.contains("`milestone/m1` conflicts with `main`"),
        "{reason}"
    );
    world.nothing_more().await;
    assert!(world.state().stuck.contains_key("M1"), "it stays");
    assert_eq!(world.calls().len(), 0);

    world.github.conflict(ROUND, "main", false);
    world.github.push(ROUND, "resolved");
    world.github.edit_branch(ROUND, |branch| branch.behind = 0);
    world.until_landed(1).await;
    assert!(world.state().stuck.is_empty());
}

#[tokio::test]
async fn a_milestone_that_github_does_not_let_go_on_says_why() {
    let mut world = World::new("round-stuck", vec![landed(1), issue(2)]);
    world.on();
    world.went_through(1);
    world.github.push("main", "m1");
    // The owner's sign-in is no fault of the milestone's.
    let signed_out = "GitHub answered 401 Unauthorized: Bad credentials";
    world.github.refuse_branch_merges(Some(signed_out));
    world.start().await;
    world.nothing_more().await;
    assert!(world.state().stuck.is_empty());
    assert_eq!(world.count(2, "implement"), 0);
    world
        .github
        .refuse_branch_merges(Some("the branch is protected"));
    world
        .until("the reason", |state| state.stuck.contains_key("M1"))
        .await;
    assert!(world.state().stuck["M1"].contains("protected"));
    world.nothing_more().await;
    assert_eq!(world.count(2, "implement"), 0);
    world.github.refuse_branch_merges(None);
    world.until_session(2, "implement").await;
    assert!(world.state().stuck.is_empty());
}

#[tokio::test]
async fn a_milestone_that_cannot_go_on_does_not_hold_the_others() {
    let mut world = World::new("round-stuck-one", vec![landed(1), issue(2)]);
    world.github.set("M2", vec![issue_of(3, "M2")]);
    world.on();
    world.went_through(1);
    world.github.push("main", "m1");
    world
        .github
        .refuse_branch_merges(Some("the branch is protected"));
    world.start().await;
    world.act(run("M2")).await;
    world.until_landed(3).await;
    assert_eq!(world.count(2, "implement"), 0);
}

#[tokio::test]
async fn the_driver_waits_between_its_reads_whatever_does_not_work() {
    let stuck = World::new("calm-stuck", vec![landed(1), issue(2)]);
    stuck.on();
    stuck.went_through(1);
    stuck.github.push("main", "m1");
    stuck
        .github
        .refuse_branch_merges(Some("the branch is protected"));

    let refused = World::new("calm-refused", vec![with_pr(1)]);
    refused.on();
    refused.went_through(1);
    refused.github.fail_merges("405");

    let ready = World::new("calm-ready", vec![landed(1)]);
    ready.round_is_ready();

    for mut world in [stuck, refused, ready] {
        world.config.interval = Duration::from_millis(50);
        world.config.slow_interval = Duration::from_millis(50);
        world.start().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before = world.github.reads();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let reads = world.github.reads() - before;
        assert!(reads <= 14, "{}: {reads} reads", world.log);
        assert!(world.calls().is_empty());
    }
}

// The own work.

#[tokio::test]
async fn the_milestones_pr_opens_as_a_draft_and_is_ready_after_its_own_work() {
    let mut world = World::new("own-work", vec![issue(1)]);
    let github = Arc::clone(&world.github);
    let (seen, looks) = std::sync::mpsc::channel();
    world.does(PR, "finish", move |_| {
        seen.send(github.pr(PR).draft).unwrap();
    });
    world.run().await;
    world.until_ready().await;
    assert!(looks.recv().unwrap(), "a draft while its session works");
    let opened = world
        .github
        .writes()
        .into_iter()
        .find_map(|write| match write {
            Write::CreatePr { number, pr } => Some((number, pr)),
            _ => None,
        });
    let (
        number,
        NewPr {
            head,
            base,
            title,
            body,
            draft,
        },
    ) = opened.unwrap();
    assert_eq!((number, draft), (PR, true));
    assert_eq!((head.as_str(), base.as_str()), (ROUND, "main"));
    assert_eq!(title, "M1");
    assert!(body.contains("Closes #1"), "{body}");
    let call = &world.calls_of(PR, "finish")[0];
    assert_eq!(call.prompt, format!("/afterhours:finish {PR}"));
    assert_eq!(call.cwd, PathBuf::from("C:/w/milestone-m1"));
    assert_eq!(
        world.steps(PR),
        [(Step::Finish, 1, DONE), (Step::Ci, 1, DONE)]
    );
    assert_eq!(world.round().finished_head, Some(world.branch_head()));
    let pr = world.github.pr(PR);
    assert_eq!((pr.draft, pr.state), (false, PrState::Open));
    // Without a gate command nothing of it shows.
    assert_eq!(world.workspace.gates(), []);
    assert!(!pr.body.contains("**Gate**"), "{}", pr.body);
    // It waits for the owner, and nothing more happens.
    world.nothing_more().await;
    assert_eq!(world.count(PR, "finish"), 1);
    assert_eq!(world.merges().len(), 1, "the driver never merges into main");
    assert!(world.github.assigned().iter().all(|issue| *issue == 1));
}

#[tokio::test]
async fn the_rounds_pr_lists_what_is_not_in_it() {
    let mut idea = issue(2);
    idea.labels = vec!["idea".to_owned()];
    let mut world = World::new("own-body", vec![issue(1), idea]);
    world.run().await;
    world.until_ready().await;
    let pr = world.round().pr.unwrap();
    let body = world.github.pr(pr).body;
    assert!(body.contains("Only an idea so far"), "{body}");
    assert!(!body.contains("Closes #2"), "{body}");
}

#[tokio::test]
async fn the_rounds_pr_says_which_issues_landed_without_checks() {
    let mut world = World::new("own-no-checks", vec![issue(1)]);
    world.github.run_checks(None);
    world.does(1, "implement", |github| {
        implement(github, 1, "Open the PR against `milestone/m1`");
        github.edit_pr(101, |pr| pr.ci = CiStatus::None);
    });
    let github = Arc::clone(&world.github);
    let (seen, looks) = std::sync::mpsc::channel();
    world.does(PR, "finish", move |_| {
        seen.send(github.pr(PR).body).unwrap();
    });
    world.run().await;
    world.until_session(PR, "finish").await;
    let body = looks.recv().unwrap();
    assert!(body.contains("No checks ran on GitHub for #1."), "{body}");
}

/// A commit that took lines out of a test.
fn weakens(sha: &str, path: &str) -> Commit {
    Commit {
        sha: sha.to_owned(),
        parent: "p".to_owned(),
        files: vec![FileChange {
            path: path.to_owned(),
            kind: ChangeKind::Changed,
            lines: Some((1, 4)),
        }],
    }
}

fn watch_tests(world: &mut World) {
    let settings = ProjectSettings {
        tests: vec!["tests/**".to_owned()],
        ..ProjectSettings::default()
    };
    world.config.settings = watch::channel(settings).1;
}

#[tokio::test]
async fn the_rounds_pr_names_the_tests_that_an_issue_and_the_own_work_changed() {
    let mut world = World::new("own-changes-tests", vec![issue(1)]);
    watch_tests(&mut world);
    let landed = weakens("m0+#101", "tests/a.rs");
    world.workspace.set_commits(vec![landed.clone()]);
    let (github, workspace) = (Arc::clone(&world.github), Arc::clone(&world.workspace));
    let (seen, looks) = std::sync::mpsc::channel();
    world.does(PR, "finish", move |_| {
        seen.send(github.pr(PR).body).unwrap();
        // What the session commits is in the text once it is ready.
        let own = weakens("0123456789", "tests/b.rs");
        workspace.set_commits(vec![landed, own]);
    });
    world.run().await;
    world.until_ready().await;
    let first = looks.recv().unwrap();
    let of_issue = "**Changed checks**\n- #1: tests/a.rs (−4)\n";
    assert!(first.contains(of_issue), "{first}");
    assert!(!first.contains("Own work"), "{first}");
    let body = world.github.pr(PR).body;
    let both = format!("{of_issue}- Own work (0123456): tests/b.rs (−4)\n");
    assert!(body.contains(&both), "{body}");
    // The window has the same.
    let shown = world.state().changed_checks(ROUND);
    assert_eq!(shown.len(), 2);
}

/// Nothing waits for git, and what it said before stays.
#[tokio::test]
async fn a_round_goes_on_when_git_does_not_say_what_changed() {
    let mut world = World::new("own-changes-away", vec![issue(1)]);
    watch_tests(&mut world);
    world
        .workspace
        .set_commits(vec![weakens("m0+#101", "tests/a.rs")]);
    let workspace = Arc::clone(&world.workspace);
    world.does(PR, "finish", move |_| {
        workspace.hide_commits(Some("no network"));
    });
    world.run().await;
    world.until_ready().await;
    let body = world.github.pr(PR).body;
    assert!(body.contains("- #1: tests/a.rs (−4)"), "{body}");

    let mut world = World::new("own-changes-never", vec![issue(1)]);
    world.workspace.hide_commits(Some("no network"));
    world.run().await;
    world.until_ready().await;
    let body = world.github.pr(PR).body;
    assert!(!body.contains("Changed checks"), "{body}");

    let mut world = World::new("own-changes-hang", vec![issue(1)]);
    world.config.changes_within = Duration::from_millis(20);
    world.workspace.hang_commits();
    world.run().await;
    world.until_ready().await;
}

#[tokio::test]
async fn everything_that_landed_closes_when_the_owner_merges_on_github() {
    let mut world = World::new("own-lists", vec![landed(1), with_pr(2), issue(3)]);
    world.round_is_ready();
    world
        .github
        .edit_pr(50, |pr| pr.body = "Closes #1".to_owned());
    world.went_through(2);
    // #3 still works, so the milestone's own work has to wait.
    world.until_killed_at(3, "implement");
    world.start().await;
    world.until_landed(2).await;
    world.until_session(3, "implement").await;
    world
        .eventually("the PR to name #2", || {
            closing_numbers(&world.github.pr(50).body) == [1, 2].into()
        })
        .await;
    let edits = |write: &Write| matches!(write, Write::EditBody { .. });
    let before = world.wrote(edits);
    world.nothing_more().await;
    assert_eq!(world.wrote(edits), before, "once is enough");
    assert_eq!(world.count(50, "finish"), 0);

    world.github.merged(50);
    world.act(Act::Stop { issue: 3 }).await;
    world.until_tidy().await;
    assert!(!world.github.issue(2).open, "its work is in main");
}

#[tokio::test]
async fn an_issue_that_moved_to_another_milestone_after_it_landed_stays_in_the_list() {
    let mut world = World::new("own-lists-moved", vec![landed(1), landed(2)]);
    world.on();
    world.went_through(1);
    world.went_through(2);
    world.github.edit_branch(ROUND, |branch| {
        branch.head = "r1".to_owned();
        branch.ahead = 1;
    });
    world.github.set("M2", Vec::new());
    world
        .github
        .edit(2, |issue| issue.milestone = Some("M2".to_owned()));
    world.start().await;
    world.until_ready().await;
    let body = world.github.pr(world.round().pr.unwrap()).body;
    assert_eq!(closing_numbers(&body), [1, 2].into(), "{body}");
    assert!(!body.contains("Not in it"), "{body}");
}

#[tokio::test]
async fn a_renamed_milestone_keeps_its_branch_and_its_pr() {
    let mut world = World::new("round-renamed", vec![landed(1), issue(3)]);
    world.on();
    world.went_through(1);
    world.until_killed_at(3, "implement");
    world.until_killed_at(3, "implement");
    world.start().await;
    world.until_session(3, "implement").await;
    world.driver().close().await;
    world.github.rename("M1", "M1 better");
    world.start().await;
    // What ran goes on under the new title.
    world.until_sessions(3, "implement", 2).await;
    let better = Entry::Milestone("M1 better".to_owned());
    let state = world.state();
    assert!(state.kept.is_on(&better));
    assert_eq!(state.running[0].entry, better);
    world.act(Act::Stop { issue: 3 }).await;
    world.until_ended(3, Outcome::Killed).await;
    world.act(go_on(3)).await;
    world.until_landed(3).await;
    assert_eq!(world.state().issue(1).map(|issue| issue.landed), Some(true));
    world.act(run("M1 better")).await;
    world
        .until("the round to be ready", |state| {
            let round = state.kept.round("M1 better");
            round.is_some_and(|round| state.is_ready(round)) && state.running.is_empty()
        })
        .await;
    let rounds = world.state().kept.rounds;
    let [round] = rounds.as_slice() else {
        panic!("{rounds:?}");
    };
    assert_eq!(round.branch, ROUND);
    let body = world.github.pr(round.pr.unwrap()).body;
    assert_eq!(closing_numbers(&body), [1, 3].into(), "{body}");
}

#[tokio::test]
async fn nothing_lands_during_the_own_work_of_a_milestone_that_was_renamed() {
    let mut world = World::new("own-renamed", vec![landed(1), with_pr(2)]);
    world.on();
    world.went_through(1);
    world.went_through(2);
    world.github.edit_pr(102, |pr| pr.unresolved_threads = 1);
    world.github.edit_branch(ROUND, |branch| {
        branch.head = "r1".to_owned();
        branch.ahead = 1;
    });
    let own = 103;
    world.until_killed_at(own, "finish");
    world.start().await;
    world.until_session(own, "finish").await;
    world.github.rename("M1", "M1 better");
    world
        .until("the new title", |state| {
            state.kept.rounds[0].milestone == "M1 better"
        })
        .await;
    let better = Entry::Milestone("M1 better".to_owned());
    assert_eq!(world.state().running[0].entry, better);
    world.github.edit_pr(102, |pr| pr.unresolved_threads = 0);
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    world.act(Act::Stop { issue: own }).await;
    world.until_landed(2).await;
}

#[tokio::test]
async fn red_ci_on_the_milestones_pr_is_fixed_before_it_is_ready() {
    let mut world = World::new("own-red", vec![issue(1)]);
    world.does(PR, "finish", |github| {
        github.run_checks(Some(CiStatus::Failure));
        github.push(ROUND, "finished");
    });
    world.does(PR, "ci", |github| {
        github.run_checks(Some(CiStatus::Success));
        fix(github, PR);
    });
    world.run().await;
    world.until_ready().await;
    assert_eq!(
        world.calls_of(PR, "ci")[0].prompt,
        format!("/afterhours:fix-ci {PR}")
    );
    assert!(world.round().finished_head.unwrap().ends_with("+fix"));
}

#[tokio::test]
async fn a_drafts_green_checks_do_not_make_a_milestone_ready() {
    let mut world = World::new("own-draft-checks", vec![issue(1)]);
    world.config.interval = Duration::from_millis(300);
    let github = Arc::clone(&world.github);
    // The workflow skipped its jobs on the draft. The real ones begin a moment after the PR is
    // ready.
    let checks = tokio::spawn(async move {
        let ready = |write: &Write| matches!(write, Write::MarkReady { .. });
        while !github.writes().iter().any(ready) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        github.run_checks(None);
        github.edit_pr(PR, |pr| pr.ci = CiStatus::Pending);
        tokio::time::sleep(Duration::from_millis(900)).await;
        github.edit_pr(PR, |pr| pr.ci = CiStatus::Success);
    });
    world.run().await;
    world.until_ready().await;
    assert!(checks.is_finished(), "ready while its checks still ran");
}

#[tokio::test]
async fn checks_that_turn_red_on_a_ready_milestone_get_a_session() {
    let mut world = World::new("own-red-late", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.github.edit_pr(50, |pr| pr.ci = CiStatus::Failure);
    world.until_session(50, "ci").await;
    world
        .until("the fixed head to pass", |state| {
            state.kept.rounds[0].finished_head.as_deref() == Some("r1+fix")
        })
        .await;
    world.until_ready().await;
    assert_eq!(world.calls().len(), 1);
}

#[tokio::test]
async fn a_conflict_no_session_can_resolve_is_the_owners_turn() {
    let mut world = World::new("own-unresolved", vec![issue(1)]);
    world.does(PR, "finish", |github| {
        github.edit_pr(PR, |pr| pr.merge_state = MergeState::Dirty);
    });
    for _ in 0..3 {
        world.does(PR, "ci", |_| {});
    }
    world.run().await;
    world.until_ended(PR, Outcome::Failed).await;
    world.nothing_more().await;
    assert_eq!(world.count(PR, "ci"), 1, "one try, not one after the other");
    let reason = &world.reasons()[0];
    assert!(reason.contains("could not resolve"), "{reason}");
}

#[tokio::test]
async fn own_work_that_fails_waits_for_the_owner() {
    let mut world = World::new("own-fails", vec![issue(1)]);
    let broke = failed(Some("s"), "exit code 1");
    world.say(PR, "finish", Script::Outcome(broke));
    world.run().await;
    world.until_ended(PR, Outcome::Failed).await;
    assert_eq!(world.reasons(), ["The last session failed: exit code 1"]);
    world.nothing_more().await;
    assert_eq!(world.count(PR, "finish"), 1);
    assert!(world.github.pr(PR).draft);
    world.act(go_on(PR)).await;
    world.until_ready().await;
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn own_work_that_asks_goes_on_with_the_owners_answer() {
    let mut world = World::new("own-asks", vec![issue(1)]);
    world.does(PR, "finish", |github| {
        github.add_comment(PR, OWNER, "Keep it?\n\n<!-- afterhours -->");
        github.edit_pr(PR, |pr| {
            pr.labels.push(NEEDS_DESIGN.to_owned());
            pr.comment_authors.push(OWNER.to_owned());
        });
    });
    world.run().await;
    world.until_ended(PR, Outcome::Stopped).await;
    let item = world.state().kept.items[0].clone();
    assert_eq!(
        (item.issue, item.reason.as_str()),
        (PR, STOPPED_WITH_QUESTION)
    );
    assert_eq!(item.question.as_deref(), Some("Keep it?"));
    world.nothing_more().await;
    assert_eq!(world.count(PR, "finish"), 1);

    world.act(go_on_with(PR, "Yes, keep it")).await;
    world.until_ready().await;
    assert!(world.github.pr(PR).labels.is_empty());
    let again = &world.calls_of(PR, "finish")[1];
    assert_eq!(again.resume.as_deref(), Some("finish-102"));
    assert!(again.prompt.contains(CHANGES_NOTE), "{}", again.prompt);
    assert!(again.prompt.ends_with("Yes, keep it"));
    assert!(!world.round().changes_asked);
}

/// The milestone's own turn.
fn m1_needs(kind: TurnKind) -> (Subject, TurnKind) {
    (Subject::Milestone("M1".to_owned()), kind)
}

/// #1 landed, and #3 waits for the owner's answer.
async fn partial(log: &str) -> World {
    let mut world = World::new(log, vec![issue(1), issue(3)]);
    world.asks(3);
    world.run().await;
    world.until_partial().await;
    world
}

#[tokio::test]
async fn a_milestones_pr_stays_a_draft_while_issues_of_it_are_missing() {
    let world = partial("partial").await;
    let pr = world.github.pr(PR);
    assert!(pr.draft);
    assert_eq!(pr.title, "M1 (1 of 2 issues)");
    let begin = "<!-- afterhours:issues -->\n**Partial:** 1 of 2 issues are in it.\n";
    assert!(pr.body.contains(begin), "{}", pr.body);
    let item = world.state().kept.item(PR, ItemKind::Look).cloned();
    assert_eq!(item.unwrap().reason, "1 of 2 issues are in it");
    let turns = [
        (Subject::Issue(3), TurnKind::Question),
        m1_needs(TurnKind::Look),
    ];
    let same = |world: &World| turns.iter().all(|turn| world.turns().contains(turn));
    assert!(
        same(&world) && world.turns().len() == 2,
        "{:?}",
        world.turns()
    );

    // Whatever its checks say, nothing begins on this head again.
    world.github.edit_pr(PR, |pr| pr.ci = CiStatus::Failure);
    world.nothing_more().await;
    assert!(
        same(&world) && world.turns().len() == 2,
        "{:?}",
        world.turns()
    );
    assert_eq!(world.steps(PR), [(Step::Finish, 1, DONE)]);
    assert!(world.github.pr(PR).draft);
}

#[tokio::test]
async fn a_partial_milestone_does_not_wait_for_the_checks_of_its_draft() {
    let mut world = World::new("partial-checks", vec![issue(1), issue(3)]);
    world.asks(3);
    world.does(PR, "finish", |github| {
        github.edit_pr(PR, |pr| pr.ci = CiStatus::None);
    });
    world.run().await;
    world.until_partial().await;
    let state = world.state();
    assert!(
        !state.kept.no_checks.default,
        "that says nothing about main"
    );
}

#[tokio::test]
async fn a_partial_milestone_the_owner_takes_as_it_is_gets_ready() {
    let world = partial("partial-accept").await;
    let text = world.refuses(Act::LandAnyway { issue: 7 }).await;
    assert_eq!(text, "#7 has no PR to land.");
    world.act(Act::LandAnyway { issue: PR }).await;
    world.until_ready().await;
    let pr = world.github.pr(PR);
    assert!(!pr.draft);
    assert_eq!(pr.title, "M1 (1 of 2 issues)", "it still says so");
    assert!(pr.body.contains("**Partial:** 1 of 2"), "{}", pr.body);
    assert!(world.turns().contains(&m1_needs(TurnKind::Merge)));
    assert!(!world.turns().contains(&m1_needs(TurnKind::Look)));
    assert_eq!(world.count(PR, "finish"), 1, "no other session");
    let steps = [(Step::Finish, 1, DONE), (Step::Ci, 1, DONE)];
    assert_eq!(world.steps(PR), steps, "the checks were waited for");
    let text = world.refuses(Act::LandAnyway { issue: PR }).await;
    assert_eq!(text, format!("#{PR} does not wait for you."));
}

#[tokio::test]
async fn an_issue_answered_while_the_pr_is_a_draft_completes_the_milestone() {
    let world = partial("own-again").await;
    let first = world.branch_head();
    assert!(world.github.pr(PR).body.contains("Waits for your answer"));

    world.act(go_on(3)).await;
    world.until_landed(3).await;
    world.until_ready().await;
    let second = world.branch_head();
    assert_ne!(first, second);
    let round = world.round();
    assert_eq!(round.finished_head, Some(second));
    assert_eq!((round.pr, round.accepted), (Some(PR), false), "the same PR");
    assert_eq!(world.count(PR, "finish"), 2);
    let pr = world.github.pr(PR);
    assert_eq!((pr.title.as_str(), pr.draft), ("M1", false));
    let body = pr.body;
    assert!(
        body.contains("Closes #1") && body.contains("Closes #3") && !body.contains("Partial"),
        "{body}"
    );
    assert_eq!(world.turns(), [m1_needs(TurnKind::Merge)]);
}

#[tokio::test]
async fn a_milestone_whose_missing_issue_closes_gets_ready_without_a_session() {
    for (log, drafts) in [("partial-closed", true), ("partial-no-drafts", false)] {
        let world = partial(log).await;
        // Where GitHub has no drafts, only the driver knows that it is not ready.
        world.github.edit_pr(PR, |pr| pr.draft = drafts);
        world.nothing_more().await;
        assert!(!world.turns().contains(&m1_needs(TurnKind::Merge)), "{log}");
        world.github.edit(3, |issue| issue.open = false);
        world
            .until("the last wait for its checks", |state| {
                let steps = state.steps.get(&PR);
                steps.is_some_and(|steps| steps.last().unwrap().step == Step::Ci)
            })
            .await;
        world.until_ready().await;
        assert_eq!(world.turns(), [m1_needs(TurnKind::Merge)], "{log}");
        assert_eq!(world.github.pr(PR).title, "M1");
        assert_eq!(world.count(PR, "finish"), 1);
    }
}

#[tokio::test]
async fn changes_asked_for_on_a_partial_milestone_need_a_look_again() {
    let world = partial("partial-changes").await;
    world.act(go_on_with(PR, "Rename it")).await;
    world.until_sessions(PR, "finish", 2).await;
    world.until_partial().await;
    assert!(world.github.pr(PR).draft);
    world.nothing_more().await;
    assert_eq!(world.count(PR, "finish"), 2);
}

#[tokio::test]
async fn what_landed_before_the_owner_accepts_still_gets_its_last_tests() {
    let world = partial("partial-accept-late").await;
    // Switched off, the milestone does nothing about it by itself.
    let off = Act::Pause {
        milestone: "M1".to_owned(),
    };
    world.act(off).await;
    world.github.push(ROUND, "newer");
    world
        .until("the new head", |state| {
            let read = state.snapshot.as_ref().unwrap();
            read.branches[ROUND].head == "newer"
        })
        .await;
    world.act(Act::LandAnyway { issue: PR }).await;
    world.until_ready().await;
    assert_eq!(world.count(PR, "finish"), 2, "its checks are not enough");
    assert_eq!(world.round().finished_head.as_deref(), Some("newer"));
}

#[tokio::test]
async fn a_partial_milestone_asks_again_when_what_could_go_on_did_not_land() {
    let world = partial("partial-again").await;
    let github = Arc::clone(&world.github);
    // The owner answers #3 while the session on the PR works, which then has nothing to push.
    world.say(PR, "finish", Script::UntilTold(completed("finish-102")));
    world.act(go_on_with(PR, "Rename it")).await;
    world.until_sessions(PR, "finish", 2).await;
    world.asks(3);
    world.act(go_on(3)).await;
    world.act(say_to(PR, "go on")).await;
    world.until_sessions(3, "implement", 2).await;
    world.until_partial().await;
    assert!(github.pr(PR).draft);
    assert!(world.turns().contains(&m1_needs(TurnKind::Look)));
}

#[tokio::test]
async fn a_partial_milestone_that_conflicts_gets_one_session_not_one_after_the_other() {
    for (log, resolves) in [("partial-conflict", false), ("partial-resolved", true)] {
        let mut world = World::new(log, vec![issue(1), issue(3)]);
        world.asks(3);
        world.does(PR, "finish", |github| {
            github.edit_pr(PR, |pr| pr.merge_state = MergeState::Dirty);
        });
        if !resolves {
            world.does(PR, "ci", |_| {});
        }
        world.run().await;
        if resolves {
            world.until_partial().await;
        } else {
            world.until_ended(PR, Outcome::Failed).await;
        }
        world.nothing_more().await;
        assert_eq!((world.count(PR, "finish"), world.count(PR, "ci")), (1, 1));
        assert!(world.github.pr(PR).draft, "{log}");
    }
}

#[tokio::test]
async fn a_ready_pr_the_owner_merges_stays_ready_though_an_issue_joined() {
    let mut joined = issue(3);
    joined.labels = vec![NEEDS_DESIGN.to_owned()];
    let mut world = World::new("partial-merge", vec![landed(1), joined]);
    world.round_is_ready();
    // What the merge leaves behind when GitHub wants the branch up to date first.
    world.keep(|kept| {
        kept.rounds[0].pr = Some(50);
        kept.rounds[0].finished_head = Some("before".to_owned());
        kept.rounds[0].updated = true;
    });
    world.start().await;
    world
        .until("the checks to pass again", |state| {
            state.kept.rounds[0].finished_head.as_deref() == Some("r1")
        })
        .await;
    world.until_ready().await;
    assert_eq!(world.count(50, "finish"), 0);
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn changes_the_owner_asks_for_go_to_the_session_that_knows_the_milestone() {
    let mut world = World::new("own-changes", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.act(go_on_with(50, "Rename it")).await;
    world.until_session(50, "finish").await;
    let call = &world.calls_of(50, "finish")[0];
    assert_eq!(call.resume.as_deref(), Some("s-finish"));
    assert!(call.prompt.starts_with("/afterhours:finish 50"));
    assert!(call.prompt.ends_with("Rename it"));
    world.until_ready().await;
}

#[tokio::test]
async fn nothing_lands_and_no_issue_starts_while_the_own_work_is_on() {
    let mut world = World::new("own-alone", vec![landed(1), with_pr(2), issue(3)]).at_once(3);
    world.round_is_ready();
    world.keep(|kept| {
        kept.rounds[0].pr = Some(50);
        kept.rounds[0].changes_asked = true;
    });
    world.went_through(2);
    world.github.edit_pr(102, |pr| pr.unresolved_threads = 1);
    world.say(50, "finish", Script::UntilTold(completed("s-finish")));
    world.start().await;
    world.until_session(50, "finish").await;
    // From here on #2 could land.
    world.github.edit_pr(102, |pr| pr.unresolved_threads = 0);
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    assert_eq!(world.count(3, "implement"), 0);
    world.act(say_to(50, "go on")).await;
    world.until_landed(2).await;
    world.until_session(3, "implement").await;
}

#[tokio::test]
async fn the_own_work_waits_for_the_issues_that_run() {
    let mut world = World::new("own-waits", vec![landed(1), issue(2)]).at_once(3);
    world.round_is_ready();
    world.until_killed_at(2, "implement");
    world.start().await;
    world.until_session(2, "implement").await;
    world.act(go_on_with(50, "rename it")).await;
    world.nothing_more().await;
    assert_eq!(world.count(50, "finish"), 0, "#2 may still land");
    world.stop_at(2, "implement").await;
    world.until_session(50, "finish").await;
}

#[tokio::test]
async fn no_issue_starts_on_a_conflict_that_waits_for_the_owner() {
    let mut world = World::new("own-conflict", vec![landed(1), issue(2)]);
    world.until_killed_at(2, "implement");
    world.round_is_ready();
    world.step(50, Step::Finish, Some("s-finish"), Some(Outcome::Failed));
    world.github.push("main", "m1");
    world.github.conflict(ROUND, "main", true);
    world.start().await;
    world
        .eventually("the try", || world.count_of(&catch_up()) == 1)
        .await;
    world.nothing_more().await;
    assert_eq!(world.calls().len(), 0);
    world.does(50, "finish", |github| {
        github.conflict(ROUND, "main", false);
        github.edit_branch(ROUND, |branch| branch.behind = 0);
        github.push(ROUND, "resolved");
    });
    world.act(go_on_with(50, "try once more")).await;
    world.until_session(2, "implement").await;
    assert_eq!(world.count(50, "finish"), 1);
}

#[tokio::test]
async fn a_pr_whose_answer_got_lost_is_found_and_not_opened_again() {
    let mut world = World::new("own-lost", vec![landed(1)]);
    world.on();
    world.went_through(1);
    world.github.edit_branch(ROUND, |branch| branch.ahead = 1);
    world.github.lose_connection();
    world.start().await;
    let opened = |write: &Write| matches!(write, Write::CreatePr { .. });
    world
        .eventually("the PR", || world.wrote(opened) == 1)
        .await;
    world.nothing_more().await;
    world.github.go_offline(false);
    world.until_ready().await;
    assert_eq!(world.wrote(opened), 1);
    assert!(
        world.state().stuck.is_empty(),
        "no fault of the milestone's"
    );
}

// The gate.

/// The exit codes in the run log of every run of the gate on PR `pr`.
fn exit_codes(world: &World, pr: u64) -> Vec<Option<i32>> {
    let steps = world.log().steps_for_issue(pr).unwrap().into_iter();
    let runs = steps.filter_map(|step| step.gate);
    runs.map(|run| run.exit_code).collect()
}

#[tokio::test]
async fn a_gate_that_passes_makes_the_milestones_pr_ready() {
    let mut world = World::new("gate-passes", vec![issue(1)]).gated();
    world.workspace.gate_never_ends();
    world.does(PR, "finish", |github| github.push(ROUND, "finished"));
    world.run().await;
    world.until_gates(1).await;
    world
        .until("the gate to show", |state| {
            let running = state.running.first();
            running.is_some_and(|on| on.transcript.as_deref() == Some("gate-1.log"))
        })
        .await;
    assert!(world.github.pr(PR).draft, "not before it passed");
    // The owner's Stop ends the command, and Continue runs it again.
    world.act(Act::Stop { issue: PR }).await;
    world.until_ended(PR, Outcome::Killed).await;
    assert!(world.github.pr(PR).draft);
    world.act(go_on(PR)).await;
    world.until_ready().await;
    let gate = Gate {
        pr: PR,
        attempt: 2,
        branch: ROUND.to_owned(),
        head: "finished".to_owned(),
        command: "ctest".to_owned(),
    };
    assert_eq!(world.workspace.gates().last(), Some(&gate));
    let pr = world.github.pr(PR);
    assert!(!pr.draft);
    let line = "\n**Gate**\n- `ctest` passed on finishe after 0 s\n";
    assert!(pr.body.contains(line), "{}", pr.body);
    let last = &world.steps(PR)[3..];
    assert_eq!(last, [(Step::Gate, 2, DONE), (Step::Ci, 1, DONE)]);
    let told = &world.calls_of(PR, "finish")[0].prompt;
    assert!(
        told.contains("writes its result into the PR itself"),
        "{told}"
    );
    world.nothing_more().await;
    assert_eq!(world.gate_heads().len(), 2);
}

#[tokio::test]
async fn a_gate_that_fails_gets_a_session_and_runs_again() {
    let mut world = World::new("gate-fixed", vec![issue(1)]).gated();
    world.workspace.gate_ends(Ok(GateEnd::Exited(3)));
    let (seen, looks) = std::sync::mpsc::channel();
    world.does(PR, "gate", move |github| {
        seen.send(github.pr(PR)).unwrap();
        fix(github, PR);
    });
    world.run().await;
    world.until_ready().await;
    let during = looks.recv().unwrap();
    assert!(during.draft);
    let failed = "- `ctest` **failed** (exit code 3) on ";
    assert!(during.body.contains(failed), "{}", during.body);
    let call = &world.calls_of(PR, "gate")[0];
    let begin = format!("/afterhours:fix-ci {PR}\n");
    assert!(call.prompt.starts_with(&begin), "{}", call.prompt);
    assert!(call.prompt.contains("exit code 3"), "{}", call.prompt);
    // The plugin's hook holds only a session that has to open a PR or ask.
    assert_eq!(call.contract, None);
    let steps = [
        (Step::Finish, 1, DONE),
        (Step::Gate, 1, DONE),
        (Step::Gate, 2, DONE),
        (Step::Ci, 1, DONE),
    ];
    assert_eq!(world.steps(PR), steps);
    assert_eq!(exit_codes(&world, PR), [Some(3), Some(0)]);
    assert_eq!(world.gate_heads()[1], world.branch_head());
    let body = world.github.pr(PR).body;
    assert!(body.contains("- `ctest` passed on "), "{body}");
}

#[tokio::test]
async fn a_gate_that_keeps_failing_is_the_owners_turn() {
    let mut world = World::new("gate-fails", vec![issue(1)]).gated();
    for _ in 0..3 {
        world.workspace.gate_ends(Ok(GateEnd::Exited(1)));
    }
    world.workspace.gate_ends(Ok(GateEnd::TimedOut));
    world.run().await;
    world.until_ended(PR, Outcome::Failed).await;
    assert_eq!(world.count(PR, "gate"), 3);
    assert_eq!(world.reasons(), ["The gate failed (it ran out of time)"]);
    let pr = world.github.pr(PR);
    assert!(pr.draft);
    let last = "- `ctest` **failed** (it ran out of time) on ";
    assert!(pr.body.contains(last), "{}", pr.body);
    let turns = world.turns();
    assert!(!turns.is_empty());
    assert!(
        turns.iter().all(|(_, kind)| *kind == TurnKind::Failed),
        "{turns:?}"
    );
    world.nothing_more().await;
    assert_eq!(world.gate_heads().len(), 4);
}

#[tokio::test]
async fn a_session_that_finds_no_fix_for_the_gate_is_the_owners_turn() {
    let mut world = World::new("gate-no-fix", vec![issue(1)]).gated();
    world.workspace.gate_ends(Ok(GateEnd::Exited(1)));
    world.does(PR, "gate", |_| {});
    world.run().await;
    world.until_ended(PR, Outcome::Failed).await;
    let reason =
        "The gate failed (exit code 1), and the session found no fix: see the PR's comments";
    assert_eq!(world.reasons(), [reason]);
    assert!(world.github.pr(PR).draft);
}

#[tokio::test]
async fn a_head_that_a_session_pushed_after_the_gate_goes_through_it_again() {
    let mut world = World::new("gate-again", vec![issue(1)]).gated();
    world.does(PR, "finish", |github| {
        github.run_checks(Some(CiStatus::Failure));
        github.push(ROUND, "finished");
    });
    world.does(PR, "ci", |github| {
        github.run_checks(Some(CiStatus::Success));
        fix(github, PR);
    });
    world.run().await;
    world.until_ready().await;
    assert_eq!(world.gate_heads(), ["finished", "finished+fix"]);
    let steps = [
        (Step::Finish, 1, DONE),
        (Step::Gate, 1, DONE),
        (Step::Ci, 1, DONE),
        (Step::Gate, 2, DONE),
        (Step::Ci, 2, DONE),
    ];
    assert_eq!(world.steps(PR), steps);
    // Checks that turn red there need no second run on the same head.
    world.until_killed_at(PR, "ci");
    world.github.edit_pr(PR, |pr| pr.ci = CiStatus::Failure);
    world.until_sessions(PR, "ci", 2).await;
    assert_eq!(world.gate_heads().len(), 2);
}

#[tokio::test]
async fn a_conflict_is_resolved_before_the_gate_runs_again() {
    let mut world = World::new("gate-conflict", vec![issue(1)]).gated();
    world.does(PR, "finish", |github| {
        github.push(ROUND, "finished");
        github.edit_pr(PR, |pr| pr.merge_state = MergeState::Dirty);
    });
    world.run().await;
    world.until_ready().await;
    assert_eq!(world.count(PR, "ci"), 1);
    assert_eq!(world.gate_heads(), ["finished", "finished+fix"]);
}

#[tokio::test]
async fn a_branch_that_was_only_brought_up_to_date_has_to_pass_the_gate() {
    let mut world = World::new("gate-updated", vec![landed(1)]).gated();
    world.round_is_ready();
    world.keep(|kept| {
        kept.rounds[0].pr = Some(50);
        kept.rounds[0].finished_head = Some("before".to_owned());
        kept.rounds[0].updated = true;
    });
    for _ in 0..4 {
        world.workspace.gate_ends(Ok(GateEnd::Exited(1)));
    }
    world.start().await;
    world.until_ended(50, Outcome::Failed).await;
    // It was ready before, and stays so on GitHub.
    assert!(!world.github.pr(50).draft);
    let turns = world.turns();
    assert!(!turns.is_empty());
    assert!(
        turns.iter().all(|(_, kind)| *kind == TurnKind::Failed),
        "{turns:?}"
    );
    assert_eq!(world.count(50, "finish"), 0, "the gate comes first");
    world.act(go_on(50)).await;
    world.until_ready().await;
    assert_eq!(world.gate_heads().len(), 5);
}

/// M1's gate failed until it was the owner's turn, because its command was wrong, and they
/// corrected it.
async fn with_a_corrected_gate(log: &str) -> World {
    let mut world = World::new(log, vec![issue(1)]).gated();
    let (settings, seen) = watch::channel(world.config.settings.borrow().clone());
    world.config.settings = seen;
    for _ in 0..4 {
        world.workspace.gate_ends(Ok(GateEnd::Exited(1)));
    }
    world.run().await;
    world.until_ended(PR, Outcome::Failed).await;
    assert_eq!((world.count(PR, "finish"), world.count(PR, "gate")), (1, 3));
    settings.send_modify(|now| now.gate = Some("ctest --preset ci".to_owned()));
    world
}

#[tokio::test]
async fn continue_without_words_after_a_failed_gate_runs_only_the_gate() {
    let world = with_a_corrected_gate("gate-corrected").await;
    let before = world.calls_for(PR).len();
    world.act(go_on(PR)).await;
    world.until_ready().await;
    assert_eq!(world.calls_for(PR).len(), before, "no session was needed");
    let last = &world.steps(PR)[5..];
    assert_eq!(last, [(Step::Gate, 5, DONE), (Step::Ci, 1, DONE)]);
    let gates = world.workspace.gates();
    assert_eq!(gates.last().unwrap().command, "ctest --preset ci");
    assert!(!world.github.pr(PR).draft);
}

#[tokio::test]
async fn continue_with_words_after_a_failed_gate_begins_with_a_session() {
    let world = with_a_corrected_gate("gate-words").await;
    world.act(go_on_with(PR, "Also rename it")).await;
    world.until_ready().await;
    let call = &world.calls_of(PR, "finish")[1];
    assert!(call.prompt.ends_with("Also rename it"), "{}", call.prompt);
    let last = &world.steps(PR)[5..];
    let steps = [
        (Step::Finish, 2, DONE),
        (Step::Gate, 5, DONE),
        (Step::Ci, 1, DONE),
    ];
    assert_eq!(last, steps);
}

#[tokio::test]
async fn words_no_session_read_come_before_the_failed_gate() {
    let world = with_a_corrected_gate("gate-unread").await;
    world.log().add_message(PR, "Mind the docs").unwrap();
    world.act(go_on(PR)).await;
    world.until_ready().await;
    let call = &world.calls_of(PR, "finish")[1];
    assert!(call.prompt.ends_with("Mind the docs"), "{}", call.prompt);
}

#[tokio::test]
async fn a_gate_that_still_fails_after_continue_gets_new_sessions() {
    let world = with_a_corrected_gate("gate-new-tries").await;
    for _ in 0..4 {
        world.workspace.gate_ends(Ok(GateEnd::Exited(1)));
    }
    world.act(go_on(PR)).await;
    world.until_sessions(PR, "gate", 6).await;
    world.until_ended(PR, Outcome::Failed).await;
    world.nothing_more().await;
    assert_eq!((world.count(PR, "finish"), world.count(PR, "gate")), (1, 6));
}

#[tokio::test]
async fn continue_without_words_after_failed_checks_only_waits_for_them_again() {
    for (log, gated) in [("ci-again", false), ("ci-again-gated", true)] {
        let mut world = World::new(log, vec![issue(1)]);
        if gated {
            world = world.gated();
        }
        world.does(PR, "finish", |github| {
            github.run_checks(Some(CiStatus::Failure));
            github.push(ROUND, "finished");
        });
        world.does(PR, "ci", |_| {});
        world.run().await;
        world.until_ended(PR, Outcome::Failed).await;
        // Something outside the branch was wrong, and the owner ran them again.
        world.github.edit_pr(PR, |pr| pr.ci = CiStatus::Success);
        world.act(go_on(PR)).await;
        world.until_ready().await;
        assert_eq!((world.count(PR, "finish"), world.count(PR, "ci")), (1, 1));
        assert_eq!(world.steps(PR).last(), Some(&(Step::Ci, 2, DONE)), "{log}");
        // It had passed on this head.
        assert_eq!(world.gate_heads().len(), usize::from(gated), "{log}");
    }
}

#[tokio::test]
async fn the_gate_runs_before_the_owner_looks_at_a_partial_milestone() {
    let mut world = World::new("gate-partial", vec![issue(1), issue(3)]).gated();
    world.asks(3);
    world.run().await;
    world.until_partial().await;
    let pr = world.github.pr(PR);
    assert!(
        pr.draft && pr.body.contains("- `ctest` passed on "),
        "{}",
        pr.body
    );
    assert_eq!(world.gate_heads().len(), 1);
    world.act(Act::LandAnyway { issue: PR }).await;
    world.until_ready().await;
    assert!(!world.github.pr(PR).draft);
    assert_eq!(world.gate_heads().len(), 1, "it passed on this head");
}

#[tokio::test]
async fn a_worktree_with_something_of_its_own_keeps_the_gate_from_running() {
    let mut world = World::new("gate-refused", vec![issue(1)]).gated();
    let why = "Its worktree has changes that are not committed";
    let end = GateEnd::Refused(why.to_owned());
    world.workspace.gate_ends(Ok(end));
    world.run().await;
    world.until_ended(PR, Outcome::Failed).await;
    let reason = "Its worktree has changes that are not committed, so the gate did not run";
    assert_eq!(world.reasons(), [reason]);
    assert!(world.github.pr(PR).draft);
    assert_eq!(world.count(PR, "gate"), 0);
    // It would be refused again: a session has to see to the worktree first.
    world.act(go_on(PR)).await;
    world.until_ready().await;
    assert_eq!(world.count(PR, "finish"), 2);
}

#[tokio::test]
async fn a_gate_that_cannot_fetch_tries_again() {
    let mut world = World::new("gate-fetch", vec![issue(1)]).gated();
    let error = anyhow::anyhow!("`git fetch origin` failed: no network");
    world.workspace.gate_ends(Err(error));
    world.run().await;
    world.until_ready().await;
    assert_eq!(world.gate_heads().len(), 2);
    let gates = world.steps(PR).into_iter();
    let gates = gates.filter(|(step, ..)| *step == Step::Gate);
    assert_eq!(gates.collect::<Vec<_>>(), [(Step::Gate, 1, DONE)]);
}

#[tokio::test]
async fn a_gate_that_is_set_later_holds_for_the_next_head() {
    let mut world = World::new("gate-later", vec![landed(1)]);
    let (settings, seen) = watch::channel(ProjectSettings::default());
    world.config.settings = seen;
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    settings.send_modify(|now| now.gate = Some("ctest".to_owned()));
    world.until("the gate", |state| state.gated).await;
    world.nothing_more().await;
    // What is ready stays so.
    world.until_ready().await;
    assert_eq!(world.workspace.gates(), []);
    world.act(go_on_with(50, "Rename it")).await;
    world.until_gates(1).await;
    world.until_ready().await;
}

// After the owner's merge.

#[tokio::test]
async fn a_merged_milestones_branch_stays_while_an_issue_of_it_runs() {
    let mut world = World::new("merged-busy", vec![landed(1), issue(2)]);
    world.round_is_ready();
    world.until_killed_at(2, "implement");
    world.start().await;
    world.until_session(2, "implement").await;
    let merge = Act::Merge {
        pr: 50,
        head: "r1".to_owned(),
        anyway: true,
    };
    world.act(merge).await;
    world.nothing_more().await;
    assert_eq!(world.count_of(&deleted(ROUND)), 0, "#2's PR goes into it");
    world.stop_at(2, "implement").await;
    world.until_tidy().await;
    assert_eq!(world.count_of(&deleted(ROUND)), 1);
}

#[tokio::test]
async fn a_merged_milestone_is_over_and_leaves_nothing_behind() {
    let mut world = World::new("merged", vec![issue(1)]);
    world.run().await;
    world.until_ready().await;
    let head = world.branch_head();
    world.act(merge_at(PR, &head)).await;
    assert_eq!(world.merges().last(), Some(&(PR, head)));
    world.until_tidy().await;
    let state = world.state();
    assert!(!state.kept.is_on(&m1()));
    assert_eq!(state.kept.run_state, RunState::Idle);
    assert!(!world.github.issue(1).open, "its PR closed the issue");
    for branch in [ROUND, &branch_of(1)] {
        assert_eq!(world.count_of(&deleted(branch)), 1, "{branch}");
        let gone = || !world.workspace.has_worktree(branch);
        world.eventually("its worktree to go", gone).await;
    }
    assert_eq!(world.count_of(&deleted("main")), 0);
    world.nothing_more().await;
    assert_eq!(world.count_of(&deleted(ROUND)), 1, "once");
}

#[tokio::test]
async fn a_merge_on_github_counts_like_one_in_the_app() {
    let mut world = World::new("merged-there", vec![landed(1), issue_with_question(2)]);
    world.round_is_ready();
    // GitHub deletes the branch with the merge.
    world.github.delete_merged_branches();
    world.start().await;
    world.until_ready().await;
    world.github.merged(50);
    world.until_tidy().await;
    let round = world.round();
    assert!(round.merged_at.is_some() && round.discarded_at.is_none());
    assert!(!world.state().kept.is_on(&m1()));
    // What was left is free for a next round, with a branch of its own.
    world.act(run_m1()).await;
    assert_eq!(world.round().branch, "milestone/m1-2");
    world.act(go_on(2)).await;
    world.until_session(2, "implement").await;
    let prompt = &world.calls_of(2, "implement")[0].prompt;
    assert!(prompt.contains("against `milestone/m1-2`"), "{prompt}");
}

fn issue_with_question(number: u64) -> Issue {
    Issue {
        labels: vec![NEEDS_DESIGN.to_owned()],
        ..issue(number)
    }
}

#[tokio::test]
async fn a_parked_issues_pr_moves_to_the_default_branch_before_its_own_one_goes() {
    // GitHub would close a PR with the branch it merges into.
    for (log, github_deletes) in [("merged-parked", false), ("merged-parked-gone", true)] {
        let mut parked = with_pr(2);
        parked.pull_requests[0].unresolved_threads = 1;
        let mut world = World::new(log, vec![landed(1), parked]);
        world.round_is_ready();
        world.went_through(2);
        if github_deletes {
            world.github.delete_merged_branches();
        }
        world.start().await;
        world.until_ready().await;
        world.act(merge_at(50, "r1")).await;
        world.until_tidy().await;
        let pr = world.github.pr(102);
        assert_eq!(pr.state, PrState::Open);
        assert_eq!(pr.base_branch, "main");
        assert_eq!(world.github.branch(ROUND), None);
        assert_eq!(world.count_of(&deleted(&branch_of(2))), 0, "it is needed");
        // It goes on by itself, and its PR waits for the owner.
        world.act(go_on(2)).await;
        world.until_session(2, "review").await;
        world.until_ended(2, Outcome::Done).await;
        world.nothing_more().await;
        assert_eq!(world.merges().len(), 1);
    }
}

#[tokio::test]
async fn a_branch_that_somebody_else_made_is_never_deleted() {
    let mut world = World::new("merged-foreign", vec![landed(1)]);
    world.round_is_ready();
    // The owner merged a PR of their own into the round.
    world.github.put_pr(PullRequest {
        state: PrState::Merged,
        head_branch: "feat/mine".to_owned(),
        base_branch: ROUND.to_owned(),
        ..green_pr(60)
    });
    world.start().await;
    world.until_ready().await;
    world.act(merge_at(50, "r1")).await;
    world.until_tidy().await;
    assert_eq!(world.count_of(&deleted("feat/mine")), 0);
    assert_eq!(world.count_of(&deleted(&branch_of(1))), 1);
}

#[tokio::test]
async fn a_round_whose_branch_is_deleted_is_over() {
    let mut world = World::new("branch-gone", vec![landed(1), issue_with_question(2)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.github.branch_deleted(ROUND);
    world
        .until("the end of the round", |state| {
            state.kept.round("M1").is_none() && !state.kept.is_on(&m1())
        })
        .await;
    world.until_tidy().await;
    // #1 is an open issue again that nobody did yet.
    world.act(run_m1()).await;
    world.until_session(1, "implement").await;
    let prompt = &world.calls_of(1, "implement")[0].prompt;
    assert!(!prompt.contains("earlier"), "{prompt}");
    assert!(prompt.contains("against `milestone/m1-2`"), "{prompt}");
    assert_ne!(world.workspace.calls()[0].1, branch_of(1), "a new branch");
}

#[tokio::test]
async fn a_pr_the_owner_closes_takes_the_milestone_off_until_it_runs_again() {
    let mut world = World::new("pr-closed-by-owner", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.github.edit_pr(50, |pr| pr.state = PrState::Closed);
    world
        .until("it to be off", |state| !state.kept.is_on(&m1()))
        .await;
    world.nothing_more().await;
    assert!(world.calls().is_empty());
    assert!(world.github.branch(ROUND).is_some(), "what landed stays");
    world.act(run_m1()).await;
    world.until_ready().await;
    let pr = world.round().pr.unwrap();
    assert_ne!(pr, 50, "a new PR for the same branch");
    assert_eq!(world.github.pr(pr).head_branch, ROUND);
}

// The owner throws it away.

#[tokio::test]
async fn a_discarded_milestone_leaves_plain_open_issues() {
    let mut own = issue(3);
    own.assignees = vec![OWNER.to_owned()];
    let mut world = World::new("discard", vec![landed(1), with_pr(2), own]);
    world.round_is_ready();
    world.went_through(2);
    world.github.edit_pr(102, |pr| pr.unresolved_threads = 1);
    world.github.put_pr(PullRequest {
        head_branch: "feat/mine".to_owned(),
        base_branch: ROUND.to_owned(),
        ..green_pr(60)
    });
    world.start().await;
    world
        .until("#2 to wait", |state| !state.kept.items.is_empty())
        .await;
    let discard = || Act::Discard {
        milestone: "M1".to_owned(),
    };
    world.act(discard()).await;
    world.until_tidy().await;
    for pr in [50, 102] {
        assert_eq!(world.github.pr(pr).state, PrState::Closed, "#{pr}");
    }
    let mine = world.github.pr(60);
    assert_eq!(
        (mine.state, mine.base_branch.as_str()),
        (PrState::Open, "main")
    );
    assert_eq!(world.github.branch(ROUND), None);
    for issue in [1, 2] {
        assert!(world.assignees(issue).is_empty(), "#{issue}");
        assert!(world.github.issue(issue).open);
    }
    assert_eq!(world.assignees(3), [OWNER], "they do that one themselves");
    let state = world.state();
    assert!(state.kept.items.is_empty() && !state.kept.is_on(&m1()));
    assert!(state.issue(1).is_some_and(|issue| !issue.landed));
    let nothing = world.refuses(discard()).await;
    assert_eq!(nothing, "M1 has no branch to discard.");
}

#[tokio::test]
async fn a_milestone_is_not_discarded_while_something_of_it_runs() {
    let mut world = World::new("discard-runs", vec![issue(1)]);
    world.say(1, "implement", until_killed("s"));
    world.run().await;
    world.until_session(1, "implement").await;
    let discard = Act::Discard {
        milestone: "M1".to_owned(),
    };
    assert_eq!(
        world.refuses(discard).await,
        "#1 still runs: stop it first."
    );
}

#[tokio::test]
async fn an_interrupted_issue_goes_with_the_milestone_the_owner_throws_away() {
    // A pause over a restart: #1 would go on at Resume.
    let mut interrupted = issue(1);
    interrupted.assignees = vec![OWNER.to_owned()];
    let mut world = World::new("discard-cut-off", vec![interrupted]);
    world.keep(|kept| kept.run_state = RunState::Paused);
    world.cut_off(1, Step::Implement, Some("s-old"), None);
    world.start().await;
    world
        .until("the first read", |state| state.snapshot.is_some())
        .await;
    let discard = Act::Discard {
        milestone: "M1".to_owned(),
    };
    world.act(discard).await;
    world.until_tidy().await;
    assert!(world.state().to_resume.is_empty());
    assert!(world.assignees(1).is_empty());

    world.act(run_m1()).await;
    world.until_session(1, "implement").await;
    let first = &world.calls()[0];
    assert_eq!(first.resume, None, "it begins anew");
    assert!(first.prompt.contains("against `milestone/m1-2`"));
}

// The owner's merge.

#[tokio::test]
async fn the_owner_merges_only_what_they_saw() {
    let mut world = World::new("merge-seen", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    let moved = world.refuses(merge_at(50, "before")).await;
    assert!(moved.contains("changed since you looked"), "{moved}");
    assert_eq!(world.merges(), []);
    // Somebody pushes after the owner looked.
    world.github.push(ROUND, "r2");
    world.refuses(merge_at(50, "r1")).await;
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn a_pr_that_a_session_still_changes_is_not_merged() {
    let mut world = World::new("merge-changing", vec![landed(1)]);
    world.round_is_ready();
    world.say(50, "finish", Script::UntilTold(completed("s-finish")));
    world.start().await;
    world
        .until("the first read", |state| state.snapshot.is_some())
        .await;
    world.act(go_on_with(50, "rename it")).await;
    world.until_session(50, "finish").await;
    let refused = world.refuses(merge_at(50, "r1")).await;
    assert!(refused.contains("still changes it"), "{refused}");
    assert_eq!(world.merges(), []);
}

#[tokio::test]
async fn changes_asked_for_while_the_pr_merges_are_refused() {
    let mut world = World::new("merge-then-changes", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.github.slow_reads(Duration::from_millis(200));
    let reads = world.github.reads();
    let driver = world.driver().clone();
    let merge = tokio::spawn(async move { driver.act(merge_at(50, "r1")).await });
    let begun = || world.github.reads() > reads;
    world.eventually("the look before the merge", begun).await;
    let refused = world.refuses(go_on_with(50, "rename it")).await;
    assert_eq!(refused, "#50 is not open.");
    merge.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_merge_that_is_worth_a_look_asks_first() {
    let mut world = World::new("merge-confirm", vec![landed(1), issue(2)]);
    world.round_is_ready();
    world.github.edit_pr(50, |pr| pr.unresolved_threads = 2);
    world.say(2, "implement", until_killed("s"));
    world.start().await;
    world.until_session(2, "implement").await;
    let asked = world.driver().act(merge_at(50, "r1")).await.unwrap_err();
    assert_eq!(asked.kind, ActErrorKind::Confirm);
    assert!(asked.text.contains("#2 still runs"), "{}", asked.text);
    assert_eq!(world.merges(), []);
    let anyway = Act::Merge {
        pr: 50,
        head: "r1".to_owned(),
        anyway: true,
    };
    world.act(anyway).await;
    assert_eq!(world.merges(), [(50, "r1".to_owned())]);
}

#[tokio::test]
async fn a_merge_that_needs_something_from_the_owner_first_says_what() {
    let mut world = World::new("merge-before", vec![landed(1)]);
    world.round_is_ready();
    world.github.edit_pr(101, |pr| {
        pr.body = "**Before merging**\n- Add the secret SMTP_KEY.\n\nCloses #1".to_owned();
    });
    world.start().await;
    world.until_ready().await;
    let asked = world.driver().act(merge_at(50, "r1")).await.unwrap_err();
    assert_eq!(asked.kind, ActErrorKind::Confirm);
    assert_eq!(asked.text, "Do this first: Add the secret SMTP_KEY (#1).");
    assert_eq!(world.merges(), []);
    let anyway = Act::Merge {
        pr: 50,
        head: "r1".to_owned(),
        anyway: true,
    };
    world.act(anyway).await;
    assert_eq!(world.merges(), [(50, "r1".to_owned())]);
}

#[tokio::test]
async fn a_pr_merges_with_a_method_that_its_branch_takes() {
    let squash = [MergeMethod::Squash, MergeMethod::Rebase];
    let methods = |world: &World| -> Vec<(u64, MergeMethod)> {
        let merge = |write| match write {
            Write::Merge { pr, method, .. } => Some((pr, method)),
            _ => None,
        };
        world
            .github
            .writes()
            .into_iter()
            .filter_map(merge)
            .collect()
    };
    let mut world = World::new("merge-method", vec![landed(1), with_pr(2)]);
    world.github.allow_methods("main", Some(&squash));
    world.github.allow_methods(ROUND, Some(&squash[1..]));
    world.round_is_ready();
    world.went_through(2);
    world.start().await;
    world.until_landed(2).await;
    world.until_ready().await;
    let head = world.round().finished_head.unwrap();
    world.act(merge_at(50, &head)).await;
    let expected = [(102, MergeMethod::Rebase), (50, MergeMethod::Squash)];
    assert_eq!(methods(&world), expected);

    // Where the rules cannot be read, the repository's settings count, and a refusal is not
    // tried again with another method: it may have another reason.
    let mut world = World::new("merge-method-unread", vec![landed(1)]);
    world.github.allow_methods("main", None);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world
        .github
        .fail_merges("Required status check is expected");
    world.refuses(merge_at(50, "r1")).await;
    assert_eq!(methods(&world), [(50, MergeMethod::Merge)]);
}

#[tokio::test]
async fn a_pr_that_must_be_up_to_date_is_updated_and_needs_only_its_checks_again() {
    let mut world = World::new("merge-behind", vec![landed(1)]);
    world.round_is_ready();
    world
        .github
        .edit_pr(50, |pr| pr.merge_state = MergeState::Behind);
    world.start().await;
    world.until_ready().await;
    let told = world.refuses(merge_at(50, "r1")).await;
    assert_eq!(
        told,
        "It was behind main and is updated now. Merge it once its checks pass."
    );
    let head = "r1+main".to_owned();
    world
        .until("the new head to pass", |state| {
            state.kept.rounds[0].finished_head == Some(head.clone()) && state.running.is_empty()
        })
        .await;
    assert!(world.calls().is_empty(), "no session for that");
    world.act(merge_at(50, &head)).await;
}

#[tokio::test]
async fn an_owners_merge_whose_answer_got_lost_counts_once_github_is_back() {
    let mut world = World::new("merge-lost", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.github.lose_connection();
    let error = world.driver().act(merge_at(50, "r1")).await.unwrap_err();
    assert_eq!(error.kind, ActErrorKind::Github);
    world.github.go_offline(false);
    world.until_tidy().await;
    assert!(world.round().merged_at.is_some());
}

#[tokio::test]
async fn the_owner_merges_also_while_the_project_is_paused() {
    let mut world = World::new("merge-paused", vec![landed(1)]);
    world.round_is_ready();
    world.start().await;
    world.until_ready().await;
    world.act(Act::PauseProject).await;
    world.act(merge_at(50, "r1")).await;
    world.until_tidy().await;
}

#[tokio::test]
async fn a_merge_and_a_landing_at_the_same_time_come_one_after_the_other() {
    let mut world = World::new("merge-race", vec![landed(1), with_pr(2)]);
    world.round_is_ready();
    world.went_through(2);
    // #2 may land in the moment the owner merges what they saw.
    world.github.slow_reads(Duration::from_millis(30));
    world.start().await;
    let merged = world.driver().act(merge_at(50, "r1")).await;
    match merged {
        Ok(()) => {
            let first = world.merges()[0].clone();
            assert_eq!(first, (50, "r1".to_owned()), "without #2");
            world.until_tidy().await;
            assert_eq!(world.github.pr(102).base_branch, "main");
        }
        Err(error) => {
            assert_eq!(error.kind, ActErrorKind::Rejected, "{}", error.text);
            assert_eq!(world.merges(), [(102, "h2".to_owned())], "#2 was first");
        }
    }
}

#[tokio::test]
async fn nothing_lands_in_the_default_branch_when_the_milestone_merges_meanwhile() {
    let mut world = World::new("land-into-main", vec![landed(1), with_pr(2)]);
    world.round_is_ready();
    world.went_through(2);
    world
        .github
        .edit_pr(50, |pr| pr.body = "Closes #1".to_owned());
    world.github.edit_pr(102, |pr| pr.unresolved_threads = 1);
    world.github.delete_merged_branches();
    world.start().await;
    world
        .until("the finding", |state| !state.kept.items.is_empty())
        .await;
    world.github.slow_reads(Duration::from_millis(300));
    world.github.edit_pr(102, |pr| pr.unresolved_threads = 0);
    world
        .until("the finding to be settled", |state| {
            state.kept.items.is_empty()
        })
        .await;
    world
        .eventually("the look before the landing", || {
            world.driver().shared.merging.try_lock().is_err()
        })
        .await;
    // The look has begun, so it shows the PR as it is now.
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The owner merges it on GitHub, which points what merged into its branch at main.
    world.github.merged(50);
    assert_eq!(world.github.pr(102).base_branch, "main");
    world.until_tidy().await;
    world.nothing_more().await;
    assert_eq!(world.merges(), [], "nobody clicked Merge on #102");
    assert_eq!(world.github.pr(102).state, PrState::Open);
}

/// As above where GitHub keeps the branch of a merged PR, which it does by itself: the milestone's
/// branch is still there, but nobody would take along what goes into it.
#[tokio::test]
async fn nothing_lands_in_a_milestone_that_merged_meanwhile() {
    let mut world = World::new("land-into-merged", vec![landed(1), with_pr(2)]);
    world.round_is_ready();
    world.went_through(2);
    world
        .github
        .edit_pr(50, |pr| pr.body = "Closes #1".to_owned());
    world.github.merges_meanwhile(50);
    world.start().await;
    world.until_tidy().await;
    world.nothing_more().await;
    assert_eq!(world.merges(), []);
    // It waits for the owner's own merge now.
    let pr = world.github.pr(102);
    assert_eq!((pr.state, pr.base_branch.as_str()), (PrState::Open, "main"));
    assert_eq!(world.turns(), [(Subject::Issue(2), TurnKind::Merge)]);
}

#[tokio::test]
async fn a_landing_that_went_into_the_default_branch_is_the_owners_turn() {
    let mut world = World::new("land-astray", vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    world.github.move_at_the_merge("main");
    world.start().await;
    world
        .until("the item", |state| !state.kept.items.is_empty())
        .await;
    assert!(!world.github.issue(1).open, "GitHub closed it");
    world.restart().await;
    world.nothing_more().await;
    let state = world.state();
    let about = crate::view::About {
        repo: "o/r",
        owner: OWNER,
        left_at: None,
    };
    let turns = crate::view::turns(&state, &crate::view::project(&state, &about));
    let [turn] = turns.as_slice() else {
        panic!("{turns:?}");
    };
    let shown = (&turn.subject, turn.kind);
    assert_eq!(shown, (&Subject::Issue(101), TurnKind::Look));
    assert_eq!(
        turn.title,
        "Went into main without your click: somebody pointed it there while it landed. Check it \
         on GitHub"
    );
    world.act(dismiss(101, TurnKind::Look)).await;
    assert!(world.reasons().is_empty());
}

#[tokio::test]
async fn a_pr_that_is_none_of_afterhours_is_not_merged() {
    let mut world = World::new("merge-foreign", vec![with_pr(1)]);
    world.on();
    world.went_through(1);
    world.github.edit_pr(101, |pr| pr.unresolved_threads = 1);
    world.github.put_pr(green_pr(60));
    world.start().await;
    let foreign = world.refuses(merge_at(60, "abc123")).await;
    assert_eq!(foreign, "#60 is not a PR of afterhours.");
    let issues = world.refuses(merge_at(101, "h1")).await;
    assert_eq!(issues, "#101 does not merge into main.");
    assert_eq!(world.merges(), []);
}
