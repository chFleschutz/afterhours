//! The driver as a whole, on the fakes of GitHub, `claude` and the worktrees: whole issues
//! (`issues`), milestones (`rounds`), what the owner does (`owner`) and what a restart finds
//! (`restarts`).

mod issues;
mod owner;
mod restarts;
mod rounds;

use std::collections::{BTreeSet, HashMap, VecDeque};

use super::prompts::*;
use super::*;
use crate::github::fake::{FakeGithub, Write, green_pr};
use crate::github::{CiStatus, Issue, NewPr, PrState, PullRequest, Relation};
use crate::model::{Act, ProblemKind, Subject, TurnKind};
use crate::picker::NEEDS_DESIGN;
use crate::runner::fake::{Call, FakeRunner, Script};
use crate::runner::{self, ClaudeError, Contract, End};
use crate::state::{Round, RunState, Switch};
use crate::worktree::fake::FakeWorkspace;

const OWNER: &str = "owner";
const ROUND: &str = "milestone/m1";
/// How a step ends that is through.
const DONE: Option<Outcome> = Some(Outcome::Done);

fn m1() -> Entry {
    Entry::Milestone("M1".to_owned())
}

/// An issue of M1 that is ready.
fn issue(number: u64) -> Issue {
    crate::github::fake::issue(number, OWNER)
}

fn issue_of(number: u64, milestone: &str) -> Issue {
    Issue {
        milestone: Some(milestone.to_owned()),
        ..issue(number)
    }
}

fn blocked(number: u64, by: u64) -> Issue {
    let blocker = Relation {
        number: by,
        open: true,
    };
    Issue {
        blocked_by: vec![blocker],
        ..issue(number)
    }
}

/// The branch the driver gives issue `number`.
fn branch_of(number: u64) -> String {
    format!("issue/{number}-issue-{number}")
}

/// The PR that a session opens for issue `number`.
fn pr_of(number: u64, base: &str) -> PullRequest {
    PullRequest {
        head_branch: branch_of(number),
        head_commit: format!("h{number}"),
        base_branch: base.to_owned(),
        ..green_pr(100 + number)
    }
}

/// An issue the driver works on, with its green PR into M1's branch.
fn with_pr(number: u64) -> Issue {
    Issue {
        assignees: vec![OWNER.to_owned()],
        pull_requests: vec![pr_of(number, ROUND)],
        ..issue(number)
    }
}

/// The same after its PR merged into M1's branch.
fn landed(number: u64) -> Issue {
    let mut issue = with_pr(number);
    issue.pull_requests[0].state = PrState::Merged;
    issue.pull_requests[0].merged_at = Some(5);
    issue
}

/// The PR of M1's round, finished, with this head.
fn round_pr(head: &str) -> PullRequest {
    PullRequest {
        title: "M1".to_owned(),
        head_branch: ROUND.to_owned(),
        head_commit: head.to_owned(),
        ..green_pr(50)
    }
}

fn completed(session: &str) -> runner::Outcome {
    ends(
        session,
        End::Completed {
            result: "ok".to_owned(),
            last: "ok".to_owned(),
            cut: false,
        },
    )
}

/// `claude` itself says this error, without a category or a status.
fn failed(session: Option<&str>, error: &str) -> runner::Outcome {
    let said = ClaudeError {
        text: error.to_owned(),
        ..ClaudeError::default()
    };
    runner::Outcome {
        session_id: session.map(str::to_owned),
        end: End::Failed {
            exit_code: Some(1),
            error: error.to_owned(),
            said: Some(said),
        },
    }
}

fn ends(session: &str, end: End) -> runner::Outcome {
    runner::Outcome {
        session_id: Some(session.to_owned()),
        end,
    }
}

fn until_killed(session: &str) -> Script {
    Script::UntilKilled {
        session_id: session.to_owned(),
    }
}

fn transcript(issue: u64, name: &str) -> PathBuf {
    crate::transcript::path("data".as_ref(), issue, name)
}

/// Says what a session does, once it starts.
type Said = Box<dyn FnOnce() -> Script + Send>;

/// What the sessions do: what a test says for an issue's step, else the step's work.
struct Sessions {
    github: Arc<FakeGithub>,
    /// By issue and step; `talk` for a session that only answers.
    said: Mutex<HashMap<(u64, String), VecDeque<Said>>>,
}

impl Sessions {
    fn answer(&self, call: &Call) -> Script {
        let (number, step) = whose(call);
        let said = {
            let mut said = self.said.lock().unwrap();
            let of_step = said.get_mut(&(number, step.clone()));
            of_step.and_then(VecDeque::pop_front)
        };
        if let Some(said) = said {
            return said();
        }
        let session = format!("{step}-{number}");
        let github = Arc::clone(&self.github);
        match step.as_str() {
            "implement" => {
                let prompt = call.prompt.clone();
                let work = move || implement(&github, number, &prompt);
                Script::Then(completed(&session), Box::new(work))
            }
            "ci" | "gate" => {
                Script::Then(completed(&session), Box::new(move || fix(&github, number)))
            }
            _ => Script::Outcome(completed(&session)),
        }
    }
}

/// The issue and the step a session works on.
fn whose(call: &Call) -> (u64, String) {
    if call.prompt.starts_with(TALK_INTRO) {
        return (folder_of(call), "talk".to_owned());
    }
    let file = call.transcript.file_name().unwrap().to_str().unwrap();
    let (step, _) = file.split_once('-').unwrap();
    (folder_of(call), step.to_owned())
}

fn folder_of(call: &Call) -> u64 {
    let folder = call.transcript.parent().unwrap().file_name().unwrap();
    folder.to_str().unwrap().parse().unwrap()
}

/// The text between backticks after `before`.
fn quoted<'a>(text: &'a str, before: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(before)?;
    rest.split('`').next()
}

/// An implement session claims the issue and opens its PR.
fn implement(github: &FakeGithub, number: u64, prompt: &str) {
    let base = quoted(prompt, "Open the PR against `").unwrap_or("main");
    let branch = quoted(prompt, "on branch `").map_or_else(|| branch_of(number), str::to_owned);
    github.edit(number, |issue| {
        issue.assignees = vec![OWNER.to_owned()];
        issue.labels.retain(|label| label != NEEDS_DESIGN);
        let open = |pr: &PullRequest| pr.state == PrState::Open;
        if !issue.pull_requests.iter().any(open) {
            let earlier = issue.pull_requests.len() as u64;
            issue.pull_requests.push(PullRequest {
                number: 100 * (1 + earlier) + number,
                head_branch: branch,
                ci: CiStatus::Pending,
                ..pr_of(number, base)
            });
        }
    });
}

/// A session that repairs the PR of issue `number`, or the PR of a round with that number.
fn fix(github: &FakeGithub, number: u64) {
    let pr = match number {
        50.. => number,
        _ => 100 + number,
    };
    let PullRequest {
        head_branch,
        head_commit,
        ..
    } = github.pr(pr);
    github.edit_pr(pr, |pr| pr.merge_state = crate::github::MergeState::Clean);
    github.conflict(ROUND, "main", false);
    if github.branch(&head_branch).is_none() {
        github.add_branch(&head_branch, &head_commit);
    }
    github.push(&head_branch, &format!("{head_commit}+fix"));
}

/// The names of the run logs that the worlds of this test run have had.
static LOGS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Two worlds with one name share a run log while both are there, and each finds the other's
/// steps in it. So a name is good for one world, also after that one is gone.
fn claim_log(log: &str) {
    let is_new = LOGS.lock().unwrap().insert(log.to_owned());
    assert!(
        is_new,
        "the run log `{log}` belongs to another world of this test run: give this one its own name"
    );
}

#[test]
#[should_panic(expected = "the run log `claimed-twice` belongs to another world")]
fn a_second_world_with_the_same_run_log_is_refused() {
    let _first = World::new("claimed-twice", Vec::new());
    World::new("claimed-twice", Vec::new());
}

/// A project with its GitHub, its PC and its run log, and the driver on them.
struct World {
    github: Arc<FakeGithub>,
    sessions: Arc<Sessions>,
    runner: Arc<FakeRunner>,
    workspace: Arc<FakeWorkspace>,
    machine: Machine,
    config: DriverConfig,
    /// The run log, which lives as long as this.
    store: Store,
    log: String,
    driver: Option<Handle>,
}

impl World {
    /// These issues are in M1, nothing is on, and every PR's checks pass. `log` names the run
    /// log: each world has its own, and a second one with the same name panics. What a restart
    /// finds is a matter of one world: [`World::start`] and [`World::restart`] open its log again.
    fn new(log: &str, issues: Vec<Issue>) -> Self {
        claim_log(log);
        let github = Arc::new(FakeGithub::with("M1", issues));
        github.run_checks(Some(CiStatus::Success));
        let sessions = Arc::new(Sessions {
            github: Arc::clone(&github),
            said: Mutex::default(),
        });
        let answers = Arc::clone(&sessions);
        Self {
            github,
            sessions,
            runner: Arc::new(FakeRunner::answering(move |call| answers.answer(call))),
            workspace: Arc::new(FakeWorkspace::new("C:/w")),
            machine: Machine::new(1),
            config: DriverConfig {
                project: "o/r".to_owned(),
                owner: OWNER.to_owned(),
                interval: Duration::from_millis(20),
                slow_interval: Duration::from_millis(20),
                idle_interval: Duration::from_millis(20),
                step_timeout: Duration::from_secs(60),
                plugin_dir: PathBuf::from("plugin"),
                data_dir: PathBuf::from("data"),
                no_checks_grace: Duration::from_millis(200),
                changes_within: Duration::from_secs(60),
                claude_again: Duration::from_millis(20),
                settings: watch::channel(ProjectSettings::default()).1,
            },
            store: Store::open_shared_memory(log).unwrap(),
            log: log.to_owned(),
            driver: None,
        }
    }

    fn at_once(self, sessions: u32) -> Self {
        self.machine.set_at_once(sessions);
        self
    }

    /// The project has a gate command.
    fn gated(mut self) -> Self {
        let settings = ProjectSettings {
            gate: Some("ctest".to_owned()),
            ..ProjectSettings::default()
        };
        self.config.settings = watch::channel(settings).1;
        self
    }

    /// The commits the gate ran on.
    fn gate_heads(&self) -> Vec<String> {
        let gates = self.workspace.gates().into_iter();
        gates.map(|gate| gate.head).collect()
    }

    /// Waits until the gate has begun so often.
    async fn until_gates(&self, count: usize) {
        self.eventually(&format!("run {count} of the gate"), || {
            self.workspace.gates().len() >= count
        })
        .await;
    }

    /// The next session of the issue's step does this.
    fn say(&self, issue: u64, step: &str, script: Script) {
        self.say_then(issue, step, move || script);
    }

    /// The same, but `script` is asked only once the session starts: for one that names a time.
    fn say_then(&self, issue: u64, step: &str, script: impl FnOnce() -> Script + Send + 'static) {
        let mut said = self.sessions.said.lock().unwrap();
        let of_step = said.entry((issue, step.to_owned())).or_default();
        of_step.push_back(Box::new(script));
    }

    /// The same, for a session that ends well after it did `work` on GitHub.
    fn does(&self, issue: u64, step: &str, work: impl FnOnce(&FakeGithub) + Send + 'static) {
        let github = Arc::clone(&self.github);
        let end = completed(&format!("{step}-{issue}"));
        self.say(
            issue,
            step,
            Script::Then(end, Box::new(move || work(&github))),
        );
    }

    /// The implement session of the issue stops with a question.
    fn asks(&self, issue: u64) {
        self.does(issue, "implement", move |github| ask(github, issue));
    }

    /// The implement session of the issue ends without a PR or a question.
    fn leaves(&self, issue: u64) {
        self.does(issue, "implement", move |github| {
            github.edit(issue, |issue| issue.assignees = vec![OWNER.to_owned()]);
        });
    }

    /// The same, also after the driver had it go on.
    fn gives_up(&self, issue: u64) {
        self.leaves(issue);
        self.leaves(issue);
    }

    /// The implement session of the issue is through, but for a command it had started.
    fn hangs(&self, issue: u64) {
        let end = End::Completed {
            result: "The tests still run".to_owned(),
            last: "The tests still run".to_owned(),
            cut: true,
        };
        let script = Script::Outcome(ends("s-hung", end));
        self.say(issue, "implement", script);
    }

    // --- What the run log has ---

    /// M1 is on with its round open, as a run before this one left it.
    fn on(&self) {
        self.keep(|_| {});
    }

    /// The same, changed.
    fn keep(&self, change: impl FnOnce(&mut Kept)) {
        let mut kept = Kept {
            run_state: RunState::Running,
            entries: vec![Switch {
                entry: m1(),
                on: true,
            }],
            rounds: vec![Round::new("M1", ROUND, 1)],
            ..Kept::default()
        };
        change(&mut kept);
        self.log().save(&kept, None, None).unwrap();
        if self.github.branch(ROUND).is_none() {
            self.github.add_branch(ROUND, "r0");
        }
    }

    fn log(&self) -> Store {
        Store::open_shared_memory(&self.log).unwrap()
    }

    /// A step that `issue` went through, or an unfinished one, on its branch.
    fn step(&self, issue: u64, step: Step, session: Option<&str>, outcome: Option<Outcome>) {
        let branch = match issue {
            50 => ROUND.to_owned(),
            _ => branch_of(issue),
        };
        self.step_on(&branch, issue, step, session, outcome);
    }

    fn step_on(
        &self,
        branch: &str,
        issue: u64,
        step: Step,
        session: Option<&str>,
        outcome: Option<Outcome>,
    ) {
        let mut log = self.log();
        let row = log.start_step(&NewStep {
            issue,
            step,
            attempt: log.next_attempt(issue, step).unwrap(),
            session_id: session.map(str::to_owned),
            worktree: Some(PathBuf::from("C:/w").join(branch.replace('/', "-"))),
            branch: Some(branch.to_owned()),
            started_at: 2,
        });
        if let Some(outcome) = outcome {
            log.end_step(row.unwrap(), 3, outcome).unwrap();
        }
    }

    /// A step of the issue that afterhours ended in, or right after.
    fn cut_off(&self, issue: u64, step: Step, session: Option<&str>, outcome: Option<Outcome>) {
        self.step(issue, step, session, outcome);
        self.runs(issue);
    }

    /// The run log says that the issue runs.
    fn runs(&self, issue: u64) {
        let kept = self.store.load().unwrap();
        self.log().save(&kept, Some((issue, &m1())), None).unwrap();
    }

    /// The issue went through all its steps.
    fn went_through(&self, issue: u64) {
        for (step, session) in [
            (Step::Implement, Some("s-implement")),
            (Step::Review, Some("s-review")),
            (Step::Ci, None),
        ] {
            self.step(issue, step, session, DONE);
        }
    }

    /// #1 landed, the round's own work is through and its PR (#50) waits for the owner. The
    /// other issues are as they are.
    fn round_is_ready(&self) {
        self.keep(|kept| {
            kept.rounds[0].pr = Some(50);
            kept.rounds[0].finished_head = Some("r1".to_owned());
        });
        self.github.put_pr(round_pr("r1"));
        self.github.edit_branch(ROUND, |branch| {
            branch.head = "r1".to_owned();
            branch.ahead = 1;
        });
        self.went_through(1);
        self.step(50, Step::Finish, Some("s-finish"), DONE);
        self.step(50, Step::Ci, None, DONE);
    }

    // --- The driver ---

    /// Starts the driver, as afterhours does when it opens the project.
    async fn start(&mut self) {
        let driver = super::start(
            self.log(),
            Arc::clone(&self.github),
            Arc::clone(&self.runner),
            Arc::clone(&self.workspace),
            self.machine.clone(),
            self.config.clone(),
        );
        self.driver = Some(driver.await.unwrap());
    }

    /// Starts the driver with nothing on, and switches M1 on.
    async fn run(&mut self) {
        self.start().await;
        self.act(run_m1()).await;
    }

    async fn restart(&mut self) {
        self.driver().close().await;
        self.start().await;
    }

    fn driver(&self) -> &Handle {
        self.driver.as_ref().expect("the driver runs")
    }

    fn state(&self) -> DriverState {
        self.driver().state()
    }

    async fn act(&self, act: Act) {
        let done = self.driver().act(act.clone()).await;
        assert_eq!(done, Ok(()), "{act:?}");
    }

    /// Why the act is refused.
    async fn refuses(&self, act: Act) -> String {
        let done = self.driver().act(act.clone()).await;
        match done {
            Err(error) => error.text,
            Ok(()) => panic!("{act:?} went through"),
        }
    }

    async fn until(&self, what: &str, mut done: impl FnMut(&DriverState) -> bool) {
        let mut state = self.driver().subscribe();
        let there = tokio::time::timeout(Duration::from_secs(10), state.wait_for(|on| done(on)));
        if there.await.is_err() {
            panic!("waited for {what}: {:#?}", self.short());
        }
    }

    /// Waits for something that is not in the state.
    async fn eventually(&self, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            if Instant::now() >= deadline {
                panic!("waited for {what}: {:#?}", self.short());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// What helps to see why a test waits in vain.
    fn short(&self) -> impl std::fmt::Debug {
        let state = self.state();
        (
            state.kept,
            state.running,
            self.prompts(),
            self.github.writes(),
        )
    }

    /// Waits until the M1's PR waits for the owner's merge.
    async fn until_ready(&self) {
        self.until("the round to be ready", |state| {
            let round = state.kept.round("M1");
            round.is_some_and(|round| state.is_ready(round)) && state.running.is_empty()
        })
        .await;
    }

    /// Waits until M1's PR waits for the owner because issues are missing.
    async fn until_partial(&self) {
        self.until("the round to need a look", |state| {
            let pr = state.kept.round("M1").and_then(|round| round.pr);
            pr.is_some_and(|pr| state.kept.item(pr, ItemKind::Look).is_some())
                && state.running.is_empty()
        })
        .await;
    }

    /// What waits for the owner, as the window lists it.
    fn turns(&self) -> Vec<(Subject, TurnKind)> {
        let state = self.state();
        let about = crate::view::About {
            repo: "o/r",
            owner: OWNER,
            left_at: None,
        };
        let turns = crate::view::turns(&state, &crate::view::project(&state, &about));
        turns
            .into_iter()
            .map(|turn| (turn.subject, turn.kind))
            .collect()
    }

    async fn until_landed(&self, issue: u64) {
        let landed = |state: &DriverState| state.issue(issue).is_some_and(|issue| issue.landed);
        self.until(&format!("#{issue} to land"), landed).await;
    }

    /// Waits until the issue's last step has ended so and its run is over.
    async fn until_ended(&self, issue: u64, outcome: Outcome) {
        self.until(&format!("#{issue} to end as {outcome:?}"), |state| {
            let last = state.steps.get(&issue).and_then(|steps| steps.last());
            !state.runs(issue) && last.is_some_and(|step| step.outcome == Some(outcome))
        })
        .await;
        // What the worker does about the end comes a little later.
        self.eventually("the end of its run", || !self.is_busy(issue))
            .await;
    }

    async fn until_session(&self, issue: u64, step: &str) {
        self.until_sessions(issue, step, 1).await;
    }

    /// Waits until the issue's step has had so many sessions.
    async fn until_sessions(&self, issue: u64, step: &str, count: usize) {
        self.eventually(&format!("{count} {step} sessions of #{issue}"), || {
            self.count(issue, step) >= count
        })
        .await;
    }

    /// The next session of the issue's step works until somebody stops it.
    fn until_killed_at(&self, issue: u64, step: &str) {
        self.say(issue, step, until_killed(&format!("s-{step}")));
    }

    /// Stops the issue once a session of this step runs, and waits for its end.
    async fn stop_at(&self, issue: u64, step: &str) {
        self.until_session(issue, step).await;
        self.act(Act::Stop { issue }).await;
        self.until_ended(issue, Outcome::Killed).await;
    }

    /// Waits until the issue's run says that it waits for this.
    async fn until_waits(&self, issue: u64, why: &str) {
        self.until(&format!("#{issue} to say: {why}"), |state| {
            let mut running = state.running.iter();
            running.any(|on| on.issue == issue && on.now.as_deref() == Some(why))
        })
        .await;
    }

    /// Waits until the issue's run waits for CI.
    async fn until_ci(&self, issue: u64) {
        self.until(&format!("#{issue} to wait for CI"), |state| {
            let mut running = state.running.iter();
            running.any(|on| on.issue == issue && on.waits_for_ci())
        })
        .await;
    }

    /// Long enough for several reads of GitHub, after which nothing may have happened.
    async fn nothing_more(&self) {
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    fn is_busy(&self, issue: u64) -> bool {
        let shared = &self.driver().shared;
        shared.busy.borrow().contains_key(&issue)
    }

    // --- What came of it ---

    fn calls(&self) -> Vec<Call> {
        self.runner.calls()
    }

    /// The sessions of an issue: once it landed, the milestone's own one may begin.
    fn calls_for(&self, issue: u64) -> Vec<Call> {
        let of = |call: &Call| whose(call).0 == issue;
        self.calls().into_iter().filter(of).collect()
    }

    /// The sessions of an issue's step.
    fn calls_of(&self, issue: u64, step: &str) -> Vec<Call> {
        let of = |call: &Call| whose(call) == (issue, step.to_owned());
        self.calls().into_iter().filter(of).collect()
    }

    fn count(&self, issue: u64, step: &str) -> usize {
        self.calls_of(issue, step).len()
    }

    /// The first line of what every session was told.
    fn prompts(&self) -> Vec<String> {
        let first = |call: Call| call.prompt.lines().next().unwrap_or_default().to_owned();
        self.calls().into_iter().map(first).collect()
    }

    fn steps(&self, issue: u64) -> Vec<(Step, u32, Option<Outcome>)> {
        let steps = self.log().steps_for_issue(issue).unwrap();
        let step = |step: StepRecord| (step.step, step.attempt, step.outcome);
        steps.into_iter().map(step).collect()
    }

    fn reasons(&self) -> Vec<String> {
        let items = self.state().kept.items;
        items.into_iter().map(|item| item.reason).collect()
    }

    fn assignees(&self, issue: u64) -> Vec<String> {
        self.github.issue(issue).assignees
    }

    /// The driver's own comments on the issue.
    fn comments(&self, issue: u64) -> Vec<String> {
        let comment = |write| match write {
            Write::Comment { number, body } if number == issue => Some(body),
            _ => None,
        };
        let writes = self.github.writes().into_iter();
        writes.filter_map(comment).collect()
    }

    /// The PRs the driver opened for an issue's branch.
    fn opened(&self) -> Vec<NewPr> {
        let open = |write| match write {
            Write::CreatePr { pr, .. } if pr.head != ROUND => Some(pr),
            _ => None,
        };
        self.github.writes().into_iter().filter_map(open).collect()
    }

    /// The PRs the driver merged, with the heads it named.
    fn merges(&self) -> Vec<(u64, String)> {
        let merge = |write| match write {
            Write::Merge { pr, head, .. } => Some((pr, head)),
            _ => None,
        };
        self.github.writes().into_iter().filter_map(merge).collect()
    }

    fn wrote(&self, write: impl Fn(&Write) -> bool) -> usize {
        self.github.writes().iter().filter(|on| write(on)).count()
    }

    fn round(&self) -> Round {
        self.state().kept.rounds.last().unwrap().clone()
    }
}

/// A session stops with a question on issue `number`.
fn ask(github: &FakeGithub, number: u64) {
    github.edit(number, |issue| {
        issue.assignees.clear();
        issue.comment_count += 1;
        issue.comment_authors.push(OWNER.to_owned());
    });
    let question = "Which one?\n\n<!-- afterhours -->";
    github.add_comment(number, OWNER, question);
}

fn run_m1() -> Act {
    run("M1")
}

fn run(milestone: &str) -> Act {
    Act::Run {
        milestone: milestone.to_owned(),
        anyway: false,
    }
}

fn go_on(issue: u64) -> Act {
    Act::Continue { issue, text: None }
}

fn go_on_with(issue: u64, text: &str) -> Act {
    Act::Continue {
        issue,
        text: Some(text.to_owned()),
    }
}

fn say_to(issue: u64, text: &str) -> Act {
    Act::Ask {
        issue,
        text: text.to_owned(),
    }
}

fn merge_at(pr: u64, head: &str) -> Act {
    Act::Merge {
        pr,
        head: head.to_owned(),
        anyway: false,
    }
}

fn dismiss(issue: u64, kind: TurnKind) -> Act {
    Act::Dismiss {
        subject: Subject::Issue(issue),
        kind,
    }
}
