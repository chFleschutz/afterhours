//! What the driver does between and beside the issues' runs: it goes on after a restart, lands
//! what is through, does each round's own work, starts the next issue and cleans up. One thing
//! at a time, each decided by [`Worker::next`] on the state as it is then.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{self, JoinSet};
use tokio::time::Instant;
use tracing::Instrument;

use super::job::{
    Job, Stage, continue_job, follows, land_job, own_begin, own_job, resume_job, same_folder,
    start_job,
};
use super::prompts::session_id_of;
use super::run::Run;
use super::{
    DriverConfig, Interrupted, Nowadays, Report, Shared, SharedStore, Sight, Unended,
    default_branch, is_away, with_store,
};
use crate::clock::now_unix;
use crate::github::{
    BranchMerge, CiStatus, Github, Issue, NewPr, PrState, PullRequest, Snapshot, closing_numbers,
    is_offline,
};
use crate::landing::{self, Landing};
use crate::machine::Machine;
use crate::model::Step;
use crate::picker::{self, Busy, Choice, LastSteps, NEEDS_DESIGN, Partial, Scene, open_pr};
use crate::runner::{KillSignal, KillSwitch, Runner};
use crate::state::{
    Approval, DriverState, Ending, Entry, Event, ItemKind, Kept, Round, RunState, Running, Switch,
    is_forgotten, last_steps,
};
use crate::store::{Outcome, StepRecord, Store, last_gate};
use crate::transcript;
use crate::worktree::{Removal, Workspace};

/// How many more issues than sessions are under way at most: those that wait for CI need no
/// place on the PC.
const BESIDE_SESSIONS: usize = 2;

/// How long a worktree that git did not remove is left alone.
const STUCK_FOR: Duration = Duration::from_secs(30 * 60);

/// How often the driver tries to remove a worktree of a round that was thrown away. Each try
/// waits a while when git works on another one.
const THROW_AWAY_TRIES: usize = 6;

/// The task that decides what happens next and starts a task for each issue.
pub(super) struct Worker<G, R, W> {
    pub github: Arc<G>,
    pub sight: Arc<Sight<G>>,
    pub runner: Arc<R>,
    pub workspace: Arc<W>,
    pub machine: Machine,
    pub store: SharedStore,
    pub config: DriverConfig,
    pub events: mpsc::Sender<Report>,
    pub nows: mpsc::UnboundedSender<Nowadays>,
    pub state: watch::Receiver<DriverState>,
    pub shared: Arc<Shared>,
}

/// What the worker remembers from one look to the next.
#[derive(Default)]
struct Desk {
    /// Interrupted issues a restart still has to go on with.
    resume: Vec<Interrupted>,
    /// Issues that were ending when afterhours ended, until that is finished.
    ending: Vec<Unended>,
    /// Those that are gone.
    clean: HashSet<Leftover>,
    /// Those that git did not remove, and when that was.
    stuck: HashMap<Leftover, Instant>,
    /// What did not work, until the next read of GitHub.
    failed: HashSet<Task>,
    /// `(PR, head)` whose merge GitHub refused, until the owner dealt with it.
    refused: HashSet<(u64, String)>,
    /// The PRs that went into a run for their landing: once at each head for each reason.
    landing: HashSet<Try>,
    /// The rounds' branches that the default branch does not go into, each with its head and
    /// how many commits it lacked.
    conflicts: HashMap<String, (String, u32)>,
    /// The same for those that had everything already, whatever the comparison says.
    level: HashMap<String, (String, u32)>,
    /// Those of [`Desk::conflicts`] that only the owner can settle, and was told of.
    told: HashSet<String>,
    /// One task per running issue.
    tasks: JoinSet<()>,
    /// The number and the title of each task's issue, for one that panics.
    issues: HashMap<task::Id, (u64, String)>,
    /// The branch each issue was started on: the state may not have its first step yet.
    branches: HashMap<u64, String>,
}

/// A worktree that nobody needs any more: its issue, its branch and the PR that merged from it.
/// Without a PR the issue closed without a merge.
type Leftover = (u64, String, Option<u64>);

impl Desk {
    /// Whether nothing is left to do about it for now.
    fn dealt_with(&self, left: &Leftover) -> bool {
        self.clean.contains(left)
            || self.stuck.contains_key(left)
            || self.failed.contains(&Task::Worktree(left.clone()))
    }
}

/// A PR, its head and why a run had to bring it to its landing.
type Try = (u64, String, &'static str);

/// Something that is not tried again before the next read of GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Task {
    Worktree(Leftover),
    Tidy(String),
    Retarget(u64),
    Land(u64),
    CatchUp(String),
    OpenPr(String),
    List(String),
}

/// The next thing to do.
enum Next {
    Nothing,
    /// The state has to show this.
    Note(Event),
    /// Remove the worktree that this issue left behind on the merged PR's branch.
    Clean(u64, Box<PullRequest>),
    /// Remove this branch's worktree, whose issue closed without a merge.
    Drop(u64, String),
    /// Remove what a round that is over left on GitHub.
    Tidy(Round),
    /// Go on with what a restart interrupted.
    Resume(Interrupted),
    /// Make this PR merge into the branch its issue goes to now.
    Retarget {
        issue: u64,
        pr: u64,
        base: String,
    },
    Land(Box<Issue>, Box<PullRequest>),
    /// Bring the default branch into a round's branch, before its next issue starts there.
    CatchUp(Round),
    /// Open a round's PR.
    OpenPr(Round),
    /// Write what landed into the round's open PR.
    List(Round),
    /// The conflict that the owner was told of is settled.
    Settled(Round),
    Start(Box<Job>),
    StartLanding(Box<Job>, Try),
}

/// What came of starting a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launched {
    Yes,
    /// The owner's new orders came first, or they are handing the issue back.
    No,
}

/// The part of the state whose change makes the worker look again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Orders {
    run_state: RunState,
    entries: Vec<Switch>,
    rounds: Vec<Round>,
    approved: BTreeMap<u64, Approval>,
    resumed: usize,
}

impl From<&DriverState> for Orders {
    fn from(state: &DriverState) -> Self {
        let kept = &state.kept;
        Self {
            run_state: kept.run_state,
            entries: kept.entries.clone(),
            rounds: kept.rounds.clone(),
            approved: kept.approved.clone(),
            resumed: state.to_resume.len(),
        }
    }
}

impl<G: Github, R: Runner, W: Workspace> Worker<G, R, W> {
    /// Works until the project closes (`over`) or the driver task has ended. No task of an
    /// issue is left after that.
    pub(super) async fn work(
        self: Arc<Self>,
        resume: Vec<Interrupted>,
        ending: Vec<Unended>,
        mut over: watch::Receiver<bool>,
    ) {
        let mut desk = Desk {
            resume,
            ending,
            ..Desk::default()
        };
        tokio::select! {
            () = self.take_work(&mut desk) => {}
            // Also when every handle is gone.
            _ = over.wait_for(|over| *over) => {}
        }
        desk.tasks.shutdown().await;
    }

    /// Does one thing after the other; with nothing left to do it waits for the next read of
    /// GitHub, an issue that ends, a new order from the owner or a free place.
    async fn take_work(self: &Arc<Self>, desk: &mut Desk) {
        let mut state = self.state.clone();
        let mut polls = self.shared.polls.subscribe();
        let mut places = self.machine.watch();
        loop {
            // The switch comes first: a Pause from here on finds it.
            let switch = KillSwitch::default();
            self.shared.kills().pass = Some(switch.clone());
            let seen = Orders::from(&*state.borrow_and_update());
            if polls.has_changed().unwrap_or(false) {
                polls.borrow_and_update();
                self.try_again(desk);
            }
            self.finish_endings(desk).await;
            let failed = desk.failed.len();
            let more = self.pass(desk, &switch.signal()).await;
            if desk.failed.len() > failed {
                // A read that ended meanwhile does not count, for what failed before either. Else
                // the same would be tried again before anything else got its turn, and for ever:
                // each try asks for the read that ends during the next one.
                polls.borrow_and_update();
            }
            if more {
                continue;
            }
            let ended = tokio::select! {
                _ = polls.changed() => {
                    self.try_again(desk);
                    continue;
                }
                () = places.changed() => continue,
                changed = state.wait_for(|now| Orders::from(now) != seen) => match changed {
                    Ok(_) => continue,
                    Err(_) => return,
                },
                Some(ended) = desk.tasks.join_next_with_id() => ended,
            };
            match ended {
                Ok((id, ())) => {
                    desk.issues.remove(&id);
                }
                Err(error) => {
                    tracing::error!("an issue's task ended: {error}");
                    if let Some((number, title)) = desk.issues.remove(&error.id()) {
                        let bug = "afterhours itself failed while it ran: see its log";
                        self.ended(number, title, Ending::Failed(bug.to_owned()))
                            .await;
                    }
                }
            }
        }
    }

    /// GitHub was read, so what did not work gets another try. A worktree that git did not
    /// remove is looked at again only after a while, or when its folder is gone.
    fn try_again(&self, desk: &mut Desk) {
        desk.failed.clear();
        desk.stuck.retain(|(_, branch, _), at| {
            at.elapsed() < STUCK_FOR && self.workspace.has_folder(branch)
        });
    }

    // --- What a restart left ---

    /// Finishes what the end of afterhours cut off for the issues that were ending: keeps them
    /// from being picked again, and tells the owner. Those it cannot do stay on the list.
    async fn finish_endings(&self, desk: &mut Desk) {
        if desk.ending.is_empty() {
            return;
        }
        // The owner handed the others back meanwhile.
        let Ok(running) = with_store(&self.store, |store| store.running()).await else {
            return;
        };
        desk.ending
            .retain(|on| running.iter().any(|(issue, _)| *issue == on.issue));
        for unended in std::mem::take(&mut desk.ending) {
            if let Err(error) = self.finish_ending(&unended).await {
                tracing::warn!(
                    issue = unended.issue,
                    "cannot finish its end yet: {error:#}"
                );
                desk.ending.push(unended);
            }
        }
    }

    async fn finish_ending(&self, unended: &Unended) -> anyhow::Result<()> {
        let number = unended.issue;
        let state = self.sight.current().await?;
        let Some(issue) = state.issue(number) else {
            // It closed meanwhile.
            self.publish(Event::Over { issue: number }).await;
            return Ok(());
        };
        let own = state.kept.round_of_pr(number).is_some();
        let mut ending = unended.ending.clone();
        if let Some(Ending::Stopped(question)) = &mut ending {
            if !issue.has_label(NEEDS_DESIGN) {
                self.github.add_label(number, NEEDS_DESIGN).await?;
                self.shared.outdated();
            }
            *question = self.question(number, None).await;
        } else if !own && issue.assignees.is_empty() {
            self.github.assign(number, &self.config.owner).await?;
            self.shared.outdated();
        }
        let title = issue.title;
        self.publish(match ending {
            Some(ending) => Event::Ended {
                issue: number,
                title,
                ending,
            },
            None => Event::Over { issue: number },
        })
        .await;
        Ok(())
    }

    /// Goes on with an issue that a restart interrupted. `false` when the owner's orders came
    /// first.
    async fn resume(
        self: &Arc<Self>,
        interrupted: Interrupted,
        state: &DriverState,
        desk: &mut Desk,
    ) -> bool {
        let number = interrupted.step.issue;
        let gone = |desk: &mut Desk| desk.resume.retain(|on| on.step.issue != number);
        let step = interrupted.step;
        let running = match with_store(&self.store, |store| store.running()).await {
            Ok(running) => running,
            Err(error) => {
                tracing::error!("cannot read the run log: {error:#}");
                return false;
            }
        };
        // The run log also knows when its milestone got another name.
        let job = match running.into_iter().find(|(issue, _)| *issue == number) {
            Some((_, entry)) => {
                let interrupted = Interrupted { step, entry };
                self.job_after_restart(&interrupted, state).await
            }
            // The owner handed it back meanwhile.
            None => None,
        };
        let Some(mut job) = job else {
            gone(desk);
            self.publish(Event::Over { issue: number }).await;
            return true;
        };
        // Nothing else ran while nothing was on.
        job.asked |= state.kept.run_state == RunState::Idle;
        if self.launch(job, true, desk).await == Launched::No {
            // Resume goes on with it.
            return false;
        }
        gone(desk);
        true
    }

    /// The job that goes on with the issue a restart interrupted, or `None` (with the step
    /// ended) when there is nothing left to do.
    async fn job_after_restart(
        &self,
        interrupted: &Interrupted,
        state: &DriverState,
    ) -> Option<Job> {
        let Interrupted { step, entry } = interrupted;
        let unfinished = step.outcome.is_none();
        let issue = state.issue(step.issue).filter(|issue| !issue.landed);
        let Some(issue) = issue else {
            tracing::info!(issue = step.issue, "the interrupted issue is over");
            if unfinished {
                self.end_row(step.id, Outcome::Done).await;
            }
            return None;
        };
        let own = state.kept.round_of_pr(issue.number).is_some();
        let session = self.session_of(step).filter(|_| unfinished);
        if unfinished
            && session.is_none()
            && !own
            && let Some(job) = self.begin_again(step, &issue, entry, state).await
        {
            return Some(job);
        }
        let asks = match step.step {
            Step::Implement => open_pr(&issue).is_none() && issue.assignees.is_empty(),
            Step::Finish => true,
            Step::Review | Step::Ci | Step::Gate => false,
        };
        if unfinished && asks && issue.has_label(NEEDS_DESIGN) {
            // Its session had stopped with a question; only the run log did not know yet.
            self.end_row(step.id, Outcome::Stopped).await;
            let question = self.question(issue.number, None).await;
            self.publish(Event::Ended {
                issue: issue.number,
                title: issue.title,
                ending: Ending::Stopped(question),
            })
            .await;
            return None;
        }
        Some(resume_job(&issue, entry.clone(), own, step, session))
    }

    /// The job of a run that was interrupted at `step`, its first one, before any session
    /// began: the same job again, made from where the run before it ended, so it keeps its
    /// note and the session it was to go on with. `None` when `step` followed another step of
    /// the same run.
    async fn begin_again(
        &self,
        step: &StepRecord,
        issue: &Issue,
        entry: &Entry,
        state: &DriverState,
    ) -> Option<Job> {
        let steps = state.steps.get(&issue.number)?;
        let mut before = steps.iter().rev().filter(|other| other.id < step.id);
        let previous = before.next();
        if previous.is_some_and(|previous| follows(previous, step)) {
            return None;
        }
        let previous = previous.filter(|step| !is_forgotten(step, issue, &state.kept));
        let session = |step: &StepRecord| self.session_of(step);
        let entry = entry.clone();
        let mut job = match (step.step, open_pr(issue)) {
            (Step::Implement, None) => {
                let gone = forgotten_branches(state, issue);
                let default = default_branch(state);
                let mut job = start_job(issue, entry, previous, &default, &gone, session);
                // The first try may have pushed to it.
                let first = step.branch.clone();
                let first = first.filter(|branch| !same_folder(branch, &default));
                job.branch = first.unwrap_or(job.branch);
                job
            }
            (Step::Implement, Some(_)) => return None,
            (Step::Review | Step::Ci | Step::Finish | Step::Gate, _) => continue_job(
                issue,
                entry,
                picker::step_back(previous?),
                previous,
                session,
            )?,
        };
        if job.begin.step() == step.step {
            job.row = Some((step.id, step.attempt));
        } else {
            let row = step.id;
            self.log(move |store| store.return_messages(row)).await;
            self.end_row(row, Outcome::Killed).await;
        }
        Some(job)
    }

    fn session_of(&self, step: &StepRecord) -> Option<String> {
        session_id_of(&self.config.data_dir, step)
    }

    // --- One thing after the other ---

    /// Does the next thing there is to do. `true`: look again at once. `false`: nothing more
    /// until something changes. A Pause (`kill`) ends it before its next write.
    async fn pass(self: &Arc<Self>, desk: &mut Desk, kill: &KillSignal) -> bool {
        self.forget_refusals(desk);
        let Some((state, busy)) = self.now(desk, false).await else {
            return false;
        };
        match self.next(&state, &busy, desk) {
            Next::Nothing => return false,
            Next::Note(event) => return self.publish(event).await,
            Next::Clean(issue, pr) => {
                self.clean(issue, &pr, &state, desk).await;
                return true;
            }
            Next::Drop(issue, branch) => {
                self.drop_unused(issue, branch, &state, desk).await;
                return true;
            }
            _ => {}
        }
        // It changes GitHub or starts a run: decide on what is there now, and let no issue's
        // own merge come in between.
        let _turn = self.shared.merging.lock().await;
        let Some((state, busy)) = self.now(desk, true).await else {
            return false;
        };
        if kill.is_requested() {
            return true;
        }
        match self.next(&state, &busy, desk) {
            Next::Nothing => false,
            Next::Note(event) => self.publish(event).await,
            Next::Clean(issue, pr) => {
                self.clean(issue, &pr, &state, desk).await;
                true
            }
            Next::Drop(issue, branch) => {
                self.drop_unused(issue, branch, &state, desk).await;
                true
            }
            Next::Tidy(round) => {
                self.tidy(&round, &state, desk).await;
                true
            }
            Next::Resume(interrupted) => self.resume(interrupted, &state, desk).await,
            Next::Retarget { issue, pr, base } => {
                match self.github.retarget(pr, &base).await {
                    Ok(()) => tracing::info!(issue, pr, %base, "retargeted"),
                    Err(error) => {
                        tracing::warn!(issue, pr, "cannot retarget: {error:#}");
                        desk.failed.insert(Task::Retarget(pr));
                    }
                }
                self.shared.outdated();
                true
            }
            Next::Land(issue, pr) => {
                self.land_now(&issue, &pr, desk).await;
                true
            }
            Next::CatchUp(round) => {
                self.catch_up(&round, &state, desk).await;
                true
            }
            Next::OpenPr(round) => {
                self.open_round_pr(&round, &state, desk, kill).await;
                true
            }
            Next::List(round) => {
                self.list_landed(&round, &state, desk, kill).await;
                true
            }
            Next::Settled(round) => {
                desk.told.remove(&round.branch);
                self.unstuck(&round, &state).await;
                true
            }
            Next::Start(job) => self.launch(*job, false, desk).await == Launched::Yes,
            Next::StartLanding(job, this) => {
                let launched = self.launch(*job, false, desk).await == Launched::Yes;
                if launched {
                    desk.landing.insert(this);
                }
                launched
            }
        }
    }

    /// The state with everything the driver did to GitHub in it, and who is busy with that
    /// state. `fresh`: as GitHub is now. `None` while GitHub does not answer.
    async fn now(&self, desk: &Desk, fresh: bool) -> Option<(DriverState, Vec<Busy>)> {
        // An issue that ends from here on looks as it did before it ended, so it stays busy
        // for this look. One that is not kept assigned yet does too.
        let mut busy = self.shared.busy();
        busy.extend(desk.ending.iter().map(|unended| Busy {
            number: unended.issue,
            entry: unended.entry.clone(),
            own: false,
            landing: false,
            talking: true,
        }));
        let state = match fresh {
            true => self.sight.look().await,
            false => self.sight.current().await,
        };
        let state = match state {
            Ok(state) => state,
            Err(error) => {
                tracing::debug!("cannot look for work: {error:#}");
                return None;
            }
        };
        let known = |on: &Busy| busy.iter().any(|other| other.number == on.number);
        let new: Vec<Busy> = self
            .shared
            .busy()
            .into_iter()
            .filter(|on| !known(on))
            .collect();
        busy.extend(new);
        Some((state, busy))
    }

    /// What did not work before is worth another try for the issues in [`Shared::retry`].
    fn forget_refusals(&self, desk: &mut Desk) {
        let retry = std::mem::take(&mut *self.shared.retry.lock().expect("lock poisoned"));
        if retry.is_empty() {
            return;
        }
        let state = self.state.borrow();
        for issue in retry.iter().filter_map(|number| state.issue(*number)) {
            for pr in &issue.pull_requests {
                desk.refused.retain(|(number, _)| *number != pr.number);
                desk.landing.retain(|(number, _, _)| *number != pr.number);
            }
        }
    }

    /// The rule for what comes next.
    fn next(&self, state: &DriverState, busy: &[Busy], desk: &Desk) -> Next {
        let log = last_steps(state);
        let Some(scene) = scene(state, &self.config.owner, &log, busy) else {
            return Next::Nothing;
        };
        // Also while the project is paused: the owner's Merge works then too.
        if let Some(next) = clean_up(state, &scene, desk) {
            return next;
        }
        let run_state = state.kept.run_state;
        // With nothing on, it was a landing the owner asked for.
        if run_state != RunState::Paused
            && let Some(interrupted) = desk.resume.first()
        {
            return Next::Resume(interrupted.clone());
        }
        // What the owner lets land also lands when its milestone is off.
        if !matches!(run_state, RunState::Running | RunState::Idle) {
            return Next::Nothing;
        }
        // Those that wait for CI need no place on the PC, but not without end.
        let most = self.machine.at_once() as usize + BESIDE_SESSIONS;
        let under_way = desk.tasks.len() < most;
        if let Some(next) = land_next(&scene, desk, run_state == RunState::Running, under_way) {
            return next;
        }
        let round = state.kept.rounds.iter().find(|round| {
            let task = Task::List(round.branch.clone());
            is_unlisted(round, &scene) && !desk.failed.contains(&task)
        });
        if let Some(round) = round {
            return Next::List(round.clone());
        }
        if run_state != RunState::Running {
            return Next::Nothing;
        }
        // Every other issue has a session or wants one: they come before a new one.
        let need_place = state.running.iter().filter(|on| !on.waits_for_ci());
        let room = under_way
            && self.machine.has_room()
            && need_place.count() < self.machine.at_once() as usize;

        // A round whose own work is due takes no new issue.
        let mut closed: BTreeSet<String> = BTreeSet::new();
        for entry in state.kept.on() {
            let Entry::Milestone(title) = entry else {
                continue;
            };
            let branch = |round: &&Round| scene.snapshot.branches.contains_key(&round.branch);
            let Some(round) = state.kept.round(title).filter(branch) else {
                closed.insert(title.clone());
                continue;
            };
            let of_round = |on: &&Busy| on.entry == *entry && !on.talking;
            let nothing_runs = !busy.iter().any(|on| of_round(&on));
            let lacks = lack(scene.snapshot, round);
            let settled = lacks.as_ref().is_some_and(|(_, behind)| *behind == 0)
                || picker::has_landed(round, scene.snapshot);
            if settled && desk.told.contains(&round.branch) {
                return Next::Settled(round.clone());
            }
            let conflict = desk.conflicts.get(&round.branch) == lacks.as_ref();
            let due = picker::own_work_due(round, &scene, conflict);
            let behind = desk.failed.contains(&Task::CatchUp(round.branch.clone()));
            let own = busy.iter().any(|on| of_round(&on) && on.own);
            if due.is_some() || conflict || behind || own {
                closed.insert(title.clone());
            }
            let Some(due) = due.filter(|_| nothing_runs) else {
                continue;
            };
            let Some(work) = round.own_work(scene.snapshot) else {
                let known = round.pr.is_some();
                if !known && !desk.failed.contains(&Task::OpenPr(round.branch.clone())) {
                    return Next::OpenPr(round.clone());
                }
                continue;
            };
            let talks = busy.iter().any(|on| on.number == work.number);
            let head = &scene.snapshot.branches[&round.branch].head;
            let past_gate = state.is_past_gate(work.number, head);
            let begin = own_begin(due, past_gate);
            let place = match begin {
                Stage::Ci => under_way,
                _ => room,
            };
            if place && !talks {
                let pr = open_pr(&work).cloned();
                let steps = state.steps.get(&work.number);
                let job = pr.map(|pr| {
                    own_job(
                        &work,
                        entry.clone(),
                        &pr,
                        begin,
                        steps.map_or(&[], Vec::as_slice),
                        round.changes_asked && begin == Stage::Finish,
                        |step| self.session_of(step),
                    )
                });
                if let Some(job) = job {
                    return Next::Start(Box::new(job));
                }
            }
        }

        // New work only when its session finds a place.
        if !room {
            return Next::Nothing;
        }
        let session = |step: &StepRecord| self.session_of(step);
        let job = match picker::choose(&scene, &closed) {
            Choice::Idle => return Next::Nothing,
            // The app shows the full drive as a problem. The next read of GitHub looks again.
            Choice::Start(_) if !self.workspace.has_space() => return Next::Nothing,
            Choice::Continue { issue, step } => {
                let last = log.get(&issue.number);
                continue_job(issue, state.kept.entry_of(issue), step, last, session)
            }
            Choice::Start(issue) => {
                let entry = state.kept.entry_of(issue);
                if let Entry::Milestone(title) = &entry
                    && let Some(round) = state.kept.round(title)
                    && let Some(lack) = lack(scene.snapshot, round)
                    && lack.1 > 0
                    && desk.level.get(&round.branch) != Some(&lack)
                {
                    return Next::CatchUp(round.clone());
                }
                let mut gone = forgotten_branches(state, issue);
                gone.extend(others_branches(state, issue, desk));
                let last = log.get(&issue.number);
                let default = &scene.snapshot.repo.default_branch;
                Some(start_job(issue, entry, last, default, &gone, session))
            }
        };
        job.map_or(Next::Nothing, |job| Next::Start(Box::new(job)))
    }

    /// Shows the job's issue as running and starts its task, unless an order of the owner's
    /// came first: then nothing happened to the issue.
    async fn launch(self: &Arc<Self>, job: Job, resumed: bool, desk: &mut Desk) -> Launched {
        let number = job.issue.number;
        let title = job.issue.title.clone();
        let branch = job.branch.clone();
        let busy = Busy {
            number,
            entry: job.entry.clone(),
            own: job.own,
            landing: job.begin == Stage::Land,
            talking: false,
        };
        if !self.shared.take(busy) {
            return Launched::No;
        }
        let coming = match job.begin {
            Stage::Ci | Stage::Land => None,
            _ if resumed => Some(self.machine.expect()),
            _ => self.machine.expect_new(),
        };
        // Another project may have taken the last room since the look for work.
        if coming.is_none() && !matches!(job.begin, Stage::Ci | Stage::Land) {
            self.shared.leave(number);
            return Launched::No;
        }
        // It may leave a worktree again.
        desk.clean
            .retain(|(issue, _, pr)| *issue != number || pr.is_some());
        let switch = KillSwitch::default();
        let signal = switch.signal();
        self.shared.kills().issues.insert(number, switch);
        // Show the issue as running before any work on it, so a Pause from now on lets it
        // finish.
        let prepares = !matches!(job.begin, Stage::Ci | Stage::Land);
        self.publish(Event::Started {
            running: Running {
                issue: number,
                title: title.clone(),
                entry: job.entry.clone(),
                own: job.own,
                step: job.begin.step(),
                since: now_unix(),
                transcript: prepares.then(|| transcript::SETUP.to_owned()),
                now: Some("Prepares its worktree".to_owned()),
            },
            resumed,
            asked: job.asked,
        })
        .await;
        // The state does not take one after a pause. One that a Stop ended since goes through
        // its run, which ends at once, so that it is recorded and stays with the owner.
        if !self.state.borrow().runs(number) && !signal.is_requested() {
            self.leave(number);
            return Launched::No;
        }
        let worker = Arc::clone(self);
        let shown = (number, title.clone());
        let own = job.own;
        let run = async move {
            let ending = worker.run_issue(job, signal, coming).await;
            match &ending {
                // The whole question is too long for the log.
                Ending::Stopped(_) => tracing::info!(issue = number, "stopped with a question"),
                _ => tracing::info!(issue = number, ?ending, "the issue ended"),
            }
            if !own && matches!(ending, Ending::Failed(_) | Ending::Killed) {
                worker.keep_claimed(number).await;
            }
            worker.ended(number, title, ending).await;
        };
        // The task keeps the project's name in the log.
        let task = desk.tasks.spawn(run.in_current_span());
        desk.issues.insert(task.id(), shown);
        desk.branches.insert(number, branch);
        Launched::Yes
    }

    /// Reports how an issue ended. The next pick waits until the state shows it (a pause).
    async fn ended(&self, issue: u64, title: String, ending: Ending) {
        self.publish(Event::Ended {
            issue,
            title,
            ending,
        })
        .await;
        self.leave(issue);
    }

    /// The worker is done with the issue.
    fn leave(&self, issue: u64) {
        self.shared.kills().issues.remove(&issue);
        self.shared.leave(issue);
    }

    /// An issue that stopped or failed stays assigned, so the driver does not take it again
    /// before the owner hands it back, even when it ended before its session claimed it. Until
    /// GitHub knows, the issue counts as busy.
    async fn keep_claimed(&self, number: u64) {
        let run = Run {
            number,
            own: None,
            branch: String::new(),
            worktree: PathBuf::new(),
            // A Stop asks for this very thing.
            kill: KillSignal::never(),
            pr: None,
            coming: Mutex::default(),
        };
        let claimed = self.sight.current().await.is_ok_and(|state| {
            let issue = state.issue(number);
            issue.is_none_or(|issue| !issue.assignees.is_empty())
        });
        if !claimed {
            let assign = || self.github.assign(number, &self.config.owner);
            let _ = self.insist(&run, "cannot assign the issue", assign).await;
        }
    }

    /// Reports an event and waits until the state shows it. `false` when the driver task has
    /// ended.
    pub(super) async fn publish(&self, event: Event) -> bool {
        let (applied, done) = oneshot::channel();
        self.events.send((event, applied)).await.is_ok() && done.await.is_ok()
    }

    pub(super) async fn current(&self) -> anyhow::Result<DriverState> {
        self.sight.current().await
    }

    // --- Landing beside the runs ---

    /// Merges an issue's PR into its round's branch. `false` when the PR is not what `pr` says
    /// any more: then nothing happened to it, and another look tells what to do.
    pub(super) async fn merge(&self, issue: u64, pr: &PullRequest) -> anyhow::Result<bool> {
        let (default, methods, round) = {
            let state = self.state.borrow();
            let Some(snapshot) = &state.snapshot else {
                return Ok(false);
            };
            let mut rounds = state.kept.rounds.iter();
            let into = |round: &&Round| round.is_open() && round.branch == pr.base_branch;
            // Another read may have ended it since the gate looked.
            let Some(round) = rounds.find(into) else {
                return Ok(false);
            };
            let own = || round.pr_in(snapshot).map(|pr| pr.number);
            let repo = &snapshot.repo;
            let default = repo.default_branch.clone();
            (default, repo.methods.clone(), round.pr.or_else(own))
        };
        let method = self.sight.method(&methods, &pr.base_branch).await;
        // GitHub merges a PR where it points at that moment, and the read behind `pr` took a
        // while. The owner may have merged the round's PR on GitHub meanwhile: then this one
        // points at the default branch, or at a branch that is over.
        let round = async {
            match round {
                Some(round) => self.github.pr_now(round).await.map(Some),
                None => Ok(None),
            }
        };
        let (now, round) = tokio::try_join!(self.github.pr_now(pr.number), round)?;
        if !landing::still_lands(pr, &now, round.as_ref(), &default) {
            tracing::info!(issue, pr = pr.number, base = %now.base_branch, "changed meanwhile");
            self.shared.outdated();
            return Ok(false);
        }
        let merged = self.github.merge(pr.number, &pr.head_commit, method).await;
        // Also after an error: it may have got through.
        self.shared.outdated();
        match &merged {
            Ok(()) => tracing::info!(issue, pr = pr.number, base = %pr.base_branch, "landed"),
            Err(error) => tracing::warn!(issue, pr = pr.number, "cannot land: {error:#}"),
        }
        if merged.as_ref().err().is_none_or(is_offline) {
            self.publish(Event::Landed {
                branch: pr.base_branch.clone(),
            })
            .await;
        }
        merged?;
        // Nothing GitHub offers rules out a change right before the merge: then the owner has
        // to know.
        match self.github.pr_now(pr.number).await {
            Ok(now) if now.base_branch == default => {
                tracing::error!(issue, pr = pr.number, "merged into the default branch");
                let (pr, into) = (pr.number, default);
                self.publish(Event::Astray { pr, into }).await;
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(issue, "cannot read where it landed: {error:#}"),
        }
        Ok(true)
    }

    async fn land_now(&self, issue: &Issue, pr: &PullRequest, desk: &mut Desk) {
        let error = match self.merge(issue.number, pr).await {
            Ok(true) => return,
            Ok(false) => {
                desk.failed.insert(Task::Land(pr.number));
                return;
            }
            Err(error) => error,
        };
        if is_away(&error) {
            desk.failed.insert(Task::Land(pr.number));
            return;
        }
        desk.refused.insert((pr.number, pr.head_commit.clone()));
        self.publish(Event::LandingRefused {
            issue: issue.number,
            title: issue.title.clone(),
            reason: format!("GitHub refused the merge: {error:#}"),
        })
        .await;
    }

    // --- Rounds ---

    /// Merges the default branch into the round's, so the next issue starts from both.
    async fn catch_up(&self, round: &Round, state: &DriverState, desk: &mut Desk) {
        let Some(snapshot) = &state.snapshot else {
            return;
        };
        let default = &snapshot.repo.default_branch;
        let Some(lack) = lack(snapshot, round) else {
            return;
        };
        let task = Task::CatchUp(round.branch.clone());
        let what = format!("bring {default} into {}", round.branch);
        match self.github.merge_branch(&round.branch, default).await {
            Ok(BranchMerge::Merged) => {
                tracing::info!(branch = %round.branch, "has the default branch's commits now");
                self.shared.outdated();
                self.unstuck(round, state).await;
            }
            Ok(BranchMerge::Nothing) => {
                desk.level.insert(round.branch.clone(), lack);
                self.unstuck(round, state).await;
            }
            Ok(BranchMerge::Conflict) => {
                tracing::info!(branch = %round.branch, "conflicts with the default branch");
                desk.conflicts.insert(round.branch.clone(), lack);
                if picker::has_landed(round, snapshot) {
                    // The own work resolves it.
                    self.unstuck(round, state).await;
                    return;
                }
                desk.told.insert(round.branch.clone());
                self.publish(Event::Stuck {
                    milestone: round.milestone.clone(),
                    reason: Some(format!(
                        "The milestone's branch `{}` conflicts with `{default}`, and no issue \
                         landed there yet. Merge `{default}` into it yourself, then the milestone \
                         goes on",
                        round.branch
                    )),
                })
                .await;
            }
            Err(error) => self.stuck(round, &what, task, &error, desk).await,
        }
    }

    /// Opens the round's PR as a draft. Its text begins with what is in the round.
    async fn open_round_pr(
        &self,
        round: &Round,
        state: &DriverState,
        desk: &mut Desk,
        kill: &KillSignal,
    ) {
        let state = &self.with_commits(round, state, kill).await;
        if kill.is_requested() {
            return;
        }
        let Some(snapshot) = &state.snapshot else {
            return;
        };
        let Some(text) = round_text(state, &round.branch, &self.config.owner, "") else {
            return;
        };
        let new = NewPr {
            head: round.branch.clone(),
            base: snapshot.repo.default_branch.clone(),
            title: text.title,
            body: text.body,
            draft: true,
        };
        match self.github.create_pr(&new).await {
            Ok(pr) => {
                tracing::info!(pr, branch = %round.branch, "opened the round's PR");
                self.shared.outdated();
                let branch = round.branch.clone();
                self.publish(Event::RoundPr { branch, pr }).await;
                self.unstuck(round, state).await;
            }
            Err(error) => {
                let task = Task::OpenPr(round.branch.clone());
                self.stuck(round, "open its pull request", task, &error, desk)
                    .await;
                // It may have got through: then the next read finds it.
                self.shared.outdated();
            }
        }
    }

    /// Writes what landed into the round's PR. The owner may merge it on GitHub at any time, and
    /// that closes only what its text names.
    async fn list_landed(
        &self,
        round: &Round,
        state: &DriverState,
        desk: &mut Desk,
        kill: &KillSignal,
    ) {
        let state = &self.with_commits(round, state, kill).await;
        if kill.is_requested() {
            return;
        }
        // Also when it worked: a text that hides what is in it would come up again and again.
        desk.failed.insert(Task::List(round.branch.clone()));
        let snapshot = state.snapshot.as_deref();
        let Some(pr) = snapshot.and_then(|read| round.pr_in(read)) else {
            return;
        };
        let Some(text) = round_text(state, &round.branch, &self.config.owner, &pr.body) else {
            return;
        };
        if text.is_on(pr) {
            return;
        }
        if let Err(error) = self.write_text(pr, &text).await {
            tracing::warn!(pr = pr.number, "cannot write what landed: {error:#}");
        }
        self.shared.outdated();
    }

    /// The state, with what the commits on the round's branch changed in it.
    async fn with_commits(
        &self,
        round: &Round,
        state: &DriverState,
        kill: &KillSignal,
    ) -> DriverState {
        let fresh = match self.note_commits(&round.branch, kill.clone()).await {
            true => self.sight.look().await.ok(),
            false => None,
        };
        fresh.unwrap_or_else(|| state.clone())
    }

    /// Has the run log know what the commits on a round's `branch` changed, and says whether
    /// there was a new one. Nothing waits long for it: what git does not say now, it says before the
    /// next text. To be called before GitHub is read, which says whose a commit is.
    pub(super) async fn note_commits(&self, branch: &str, kill: KillSignal) -> bool {
        let noted = async {
            let (on, default) = (branch.to_owned(), self.sight.default_branch());
            let known = move |store: &mut Store| store.commits(&BTreeSet::from([on]));
            let known = with_store(&self.store, known).await?;
            let known = known.into_values().flatten().map(|commit| commit.sha);
            let known = known.collect();
            let line = self.workspace.commits(branch, &default, &known, kill);
            let line = tokio::time::timeout(self.config.changes_within, line).await;
            let line = line.context("git takes too long")??;
            let (on, any) = (branch.to_owned(), !line.new.is_empty());
            let keep = move |store: &mut Store| store.keep_commits(&on, &line);
            with_store(&self.store, keep).await?;
            anyhow::Ok(any)
        };
        noted.await.unwrap_or_else(|error| {
            tracing::warn!(%branch, "cannot see what its commits changed: {error:#}");
            false
        })
    }

    /// Writes what differs into the round's PR.
    pub(super) async fn write_text(
        &self,
        pr: &PullRequest,
        text: &RoundText,
    ) -> anyhow::Result<()> {
        if text.title != pr.title {
            self.github.edit_pr_title(pr.number, &text.title).await?;
        }
        if text.body != pr.body {
            self.github.edit_pr_body(pr.number, &text.body).await?;
        }
        Ok(())
    }

    /// GitHub did not do what the round needs. The owner hears of it when it said no.
    async fn stuck(
        &self,
        round: &Round,
        what: &str,
        task: Task,
        error: &anyhow::Error,
        desk: &mut Desk,
    ) {
        tracing::warn!(branch = %round.branch, "cannot {what}: {error:#}");
        desk.failed.insert(task);
        if !is_away(error) {
            self.publish(Event::Stuck {
                milestone: round.milestone.clone(),
                reason: Some(format!("GitHub did not {what}: {error:#}")),
            })
            .await;
        }
    }

    async fn unstuck(&self, round: &Round, state: &DriverState) {
        if state.stuck.contains_key(&round.milestone) {
            self.publish(Event::Stuck {
                milestone: round.milestone.clone(),
                reason: None,
            })
            .await;
        }
    }

    // --- What is left behind ---

    /// Removes the worktree that issue `number` left behind on `pr`'s branch.
    async fn clean(&self, number: u64, pr: &PullRequest, state: &DriverState, desk: &mut Desk) {
        let removal = self.workspace.remove(&pr.head_branch, &pr.head_commit);
        let removal = removal.await;
        // A closed issue is not in the read. Its PR's title says the same, or close to it.
        let title = state.issue(number).map(|issue| issue.title);
        let title = title.unwrap_or_else(|| pr.title.clone());
        let left = (number, pr.head_branch.clone(), Some(pr.number));
        self.removed(left, title, removal, state, desk).await;
    }

    /// Removes the worktree of an issue that closed without a merge, when nothing was done in
    /// it. Else the owner decides.
    async fn drop_unused(&self, number: u64, branch: String, state: &DriverState, desk: &mut Desk) {
        let default = state.snapshot.iter().map(|on| &on.repo.default_branch);
        let rounds = state.kept.rounds.iter().map(|round| &round.branch);
        let bases: Vec<String> = default.chain(rounds).cloned().collect();
        let removal = self.workspace.remove_unused(&branch, &bases).await;
        // The read has nothing of a closed issue, so its branch has to name it.
        let title = branch.clone();
        let left = (number, branch, None);
        self.removed(left, title, removal, state, desk).await;
    }

    /// Notes how the removal of a worktree went, and tells the owner of one that stays.
    async fn removed(
        &self,
        left: Leftover,
        title: String,
        removal: anyhow::Result<Removal>,
        state: &DriverState,
        desk: &mut Desk,
    ) {
        let (number, branch) = (left.0, left.1.clone());
        let reason = match removal {
            Ok(removal @ (Removal::Removed | Removal::Absent)) => {
                if removal == Removal::Removed {
                    tracing::info!(issue = number, %branch, "removed its worktree");
                }
                desk.clean.insert(left);
                // A closed issue may have left another one, which is what the item is about.
                let other = |step: &StepRecord| {
                    let on = step.branch.as_ref().filter(|on| **on != branch);
                    on.is_some_and(|on| self.workspace.has_folder(on))
                };
                let mut steps = state.steps.get(&number).into_iter().flatten();
                if state.issue(number).is_none() && steps.any(other) {
                    return;
                }
                let kinds = [ItemKind::WorktreeKept, ItemKind::WorktreeSeen];
                if kinds
                    .iter()
                    .any(|kind| state.kept.item(number, *kind).is_some())
                {
                    self.publish(Event::WorktreeGone { issue: number }).await;
                }
                return;
            }
            Ok(Removal::Refused(reason)) => {
                desk.failed.insert(Task::Worktree(left));
                reason
            }
            Ok(Removal::Stuck(reason)) => {
                tracing::warn!(issue = number, %branch, "cannot remove its worktree: {reason}");
                desk.stuck.insert(left, Instant::now());
                reason
            }
            Err(error) => {
                tracing::warn!(issue = number, %branch, "its worktree has to wait: {error:#}");
                desk.failed.insert(Task::Worktree(left));
                return;
            }
        };
        self.publish(Event::WorktreeKept {
            issue: number,
            title,
            reason,
        })
        .await;
    }

    /// Removes what a round that is over left on GitHub, unless GitHub did it already. What is
    /// still open into its branch moves to the default one, or goes with a round the owner
    /// threw away.
    async fn tidy(&self, round: &Round, state: &DriverState, desk: &mut Desk) {
        let Some(snapshot) = &state.snapshot else {
            return;
        };
        match self.tidy_up(round, state, snapshot).await {
            Ok(()) => {
                tracing::info!(branch = %round.branch, "tidied up after the round");
                let branch = round.branch.clone();
                self.publish(Event::Tidied { branch }).await;
            }
            Err(error) => {
                tracing::warn!(branch = %round.branch, "cannot tidy up yet: {error:#}");
                desk.failed.insert(Task::Tidy(round.branch.clone()));
            }
        }
        self.shared.outdated();
    }

    /// `Err` only while GitHub cannot be asked: what it refuses stays as it is.
    async fn tidy_up(
        &self,
        round: &Round,
        state: &DriverState,
        snapshot: &Snapshot,
    ) -> anyhow::Result<()> {
        let refused = |done: anyhow::Result<()>| match done {
            Err(error) if !is_away(&error) => {
                tracing::warn!(branch = %round.branch, "GitHub refused: {error:#}");
                Ok(())
            }
            done => done,
        };
        let (default, owner) = (&snapshot.repo.default_branch, &self.config.owner);
        let discarded = round.discarded_at.is_some();
        // The branches of the driver's own runs: the owner may merge others into the round.
        let steps = || state.steps.values().flatten();
        let ours = |branch: &str| {
            let mut steps = steps();
            steps.any(|step| step.branch.as_deref() == Some(branch))
        };
        if let Some(at) = round.discarded_at {
            let in_round = |step: &StepRecord| (round.created_at..=at).contains(&step.started_at);
            for issue in &snapshot.issues {
                let ran = state.steps.get(&issue.number).into_iter().flatten();
                let of_round = issue.milestone.as_deref() == Some(&round.milestone);
                if of_round && !issue.assignees.is_empty() && ran.into_iter().any(in_round) {
                    refused(self.github.unassign(issue.number, owner).await)?;
                }
            }
            if let Some(pr) = round.pr_in(snapshot)
                && pr.state == PrState::Open
            {
                refused(self.github.close_pr(pr.number).await)?;
            }
        }
        let into = |pr: &&PullRequest| pr.base_branch == round.branch;
        for pr in snapshot.prs.iter().filter(into) {
            if pr.state != PrState::Open {
                continue;
            }
            let thrown_away = discarded && !pr.from_fork && ours(&pr.head_branch);
            refused(match thrown_away {
                true => self.github.close_pr(pr.number).await,
                false => self.github.retarget(pr.number, default).await,
            })?;
        }
        if snapshot.branches.contains_key(&round.branch) {
            refused(self.github.delete_branch(&round.branch).await)?;
        }
        let in_use = |branch: &str| {
            let mut open = snapshot.prs.iter().filter(|pr| pr.state == PrState::Open);
            open.any(|pr| pr.head_branch == branch && pr.base_branch != round.branch)
        };
        for pr in snapshot.prs.iter().filter(into) {
            let branch = &pr.head_branch;
            let done = pr.state == PrState::Merged || discarded;
            if done && !pr.from_fork && ours(branch) && branch != default && !in_use(branch) {
                refused(self.github.delete_branch(branch).await)?;
            }
            if discarded && !pr.from_fork && ours(branch) {
                self.throw_away(branch, &pr.head_commit).await;
            }
        }
        if discarded && let Some(head) = snapshot.branches.get(&round.branch) {
            self.throw_away(&round.branch, &head.head).await;
        }
        Ok(())
    }

    /// Removes a worktree of a round the owner threw away. One with work that is nowhere else
    /// stays.
    async fn throw_away(&self, branch: &str, head: &str) {
        // Nothing comes back to it later, so git gets a few tries.
        for _ in 0..THROW_AWAY_TRIES {
            match self.workspace.remove(branch, head).await {
                Ok(Removal::Removed | Removal::Absent) => return,
                Ok(Removal::Refused(reason) | Removal::Stuck(reason)) => {
                    tracing::info!(%branch, "keeps the worktree: {reason}");
                    return;
                }
                Err(error) => tracing::warn!(%branch, "cannot remove the worktree: {error:#}"),
            }
        }
    }
}

/// What the picker looks at. `None` before the first read.
pub(super) fn scene<'a>(
    state: &'a DriverState,
    owner: &'a str,
    log: &'a LastSteps,
    busy: &'a [Busy],
) -> Option<Scene<'a>> {
    Some(Scene {
        snapshot: state.snapshot.as_ref()?,
        kept: &state.kept,
        owner,
        log,
        busy,
    })
}

/// What the PR of a round says.
pub(super) struct RoundText {
    pub title: String,
    pub body: String,
    /// Issues are missing, and the owner has not taken the round as it is.
    pub waits: Option<Partial>,
    /// The driver can go on with some of them by itself.
    pub goes_on: bool,
}

impl RoundText {
    pub fn is_on(&self, pr: &PullRequest) -> bool {
        self.title == pr.title && self.body == pr.body
    }
}

/// The title and the text of the PR of the open round on `branch`: `existing` with what is in the
/// round now. `None` once the round is over.
pub(super) fn round_text(
    state: &DriverState,
    branch: &str,
    owner: &str,
    existing: &str,
) -> Option<RoundText> {
    let log = last_steps(state);
    let mut rounds = state.kept.rounds.iter();
    let round = rounds.find(|round| round.is_open() && round.branch == branch);
    let (scene, round) = (scene(state, owner, &log, &[])?, round?);
    let contents = picker::contents(round, scene.snapshot);
    let partial = contents.partial();
    let entry = Entry::Milestone(round.milestone.clone());
    let why = |issue| (issue, picker::left_out(issue, &scene));
    let open: Vec<_> = contents.open.iter().copied().map(why).collect();
    let no_checks = state.kept.no_checks.round;
    let pr = round.pr_in(scene.snapshot);
    let steps = pr.and_then(|pr| state.steps.get(&pr.number));
    let gate = steps.and_then(|steps| last_gate(steps));
    Some(RoundText {
        title: landing::round_title(&round.milestone, partial),
        body: landing::round_body(
            existing,
            &contents.landed,
            &open,
            no_checks,
            partial,
            gate,
            &state.changed_checks(branch),
        ),
        // One that was only brought up to date for the owner's merge was ready before.
        waits: partial.filter(|_| !round.accepted && !round.updated),
        goes_on: state.kept.is_on(&entry) && !picker::can_run(&scene, &entry).is_empty(),
    })
}

/// Whether something landed in the round that its open PR would not close. While the round's
/// own work is on, its session writes the text.
fn is_unlisted(round: &Round, scene: &Scene) -> bool {
    let Some(pr) = round.pr_in(scene.snapshot).filter(|_| round.is_open()) else {
        return false;
    };
    let own = scene.busy.iter().any(|on| on.number == pr.number);
    let closes = closing_numbers(&pr.body);
    let landed = picker::contents(round, scene.snapshot).landed;
    let mut landed = landed.iter().map(|(issue, _)| issue.number);
    pr.state == PrState::Open && !own && landed.any(|number| !closes.contains(&number))
}

/// The round's head and how many commits of the default branch it lacks.
fn lack(snapshot: &Snapshot, round: &Round) -> Option<(String, u32)> {
    let branch = snapshot.branches.get(&round.branch)?;
    Some((branch.head.clone(), branch.behind))
}

/// The branches of the issue's runs in rounds the owner threw away.
fn forgotten_branches(state: &DriverState, issue: &Issue) -> BTreeSet<String> {
    let steps = state.steps.get(&issue.number).into_iter().flatten();
    steps
        .filter(|step| is_forgotten(step, issue, &state.kept))
        .filter_map(|step| step.branch.clone())
        .collect()
}

/// The branches that are another issue's: it ran there, is about to, or has a PR from there. Two
/// issues may name the same one, and in one worktree they would work over each other.
fn others_branches(state: &DriverState, issue: &Issue, desk: &Desk) -> BTreeSet<String> {
    let number = issue.number;
    let steps = state.steps.iter().filter(|(other, _)| **other != number);
    let ran = steps.flat_map(|(_, steps)| steps.iter().filter_map(|step| step.branch.clone()));
    let started = desk.branches.iter().filter(|(other, _)| **other != number);
    let started = started.map(|(_, branch)| branch.clone());
    let own = |pr: &PullRequest| issue.pull_requests.iter().any(|on| on.number == pr.number);
    let prs = state.snapshot.iter().flat_map(|read| &read.prs);
    let prs = prs.filter(|pr| !pr.from_fork && !own(pr));
    ran.chain(started)
        .chain(prs.map(|pr| pr.head_branch.clone()))
        .collect()
}

/// What is over and still there: worktrees of merged PRs, and what a round left on GitHub.
fn clean_up(state: &DriverState, scene: &Scene, desk: &Desk) -> Option<Next> {
    let used = used_branches(scene);
    let merged = scene.snapshot.prs.iter();
    let merged = merged.filter(|pr| pr.state == PrState::Merged && !pr.from_fork);
    for pr in merged.filter(|pr| !used.contains(pr.head_branch.as_str()) && left_over(scene, pr)) {
        // The run log says which branches are the driver's own: another one's worktree may be
        // where the owner works. Most of its issues are closed by now.
        for (number, steps) in state.steps.iter() {
            let ran = |step: &StepRecord| step.branch.as_ref() == Some(&pr.head_branch);
            if steps.iter().any(ran)
                && !scene.busy.iter().any(|on| on.number == *number)
                && !desk.dealt_with(&(*number, pr.head_branch.clone(), Some(pr.number)))
            {
                return Some(Next::Clean(*number, Box::new(pr.clone())));
            }
        }
    }
    if let Some((number, branch)) = dropped(state, scene, desk, &used) {
        return Some(Next::Drop(number, branch));
    }
    let over = |round: &&Round| {
        let entry = Entry::Milestone(round.milestone.clone());
        let mut busy = scene.busy.iter();
        !round.is_open()
            && !round.tidied
            && !busy.any(|on| on.entry == entry)
            && !desk.failed.contains(&Task::Tidy(round.branch.clone()))
    };
    let round = state.kept.rounds.iter().find(over)?;
    Some(Next::Tidy(round.clone()))
}

/// An issue of the driver's that closed without a merge, and the branch it ran on: no PR in the
/// read has it, and no other issue needs it. The state shows all that the driver did, so an
/// issue that is not in it is closed or gone.
fn dropped(
    state: &DriverState,
    scene: &Scene,
    desk: &Desk,
    used: &HashSet<&str>,
) -> Option<(u64, String)> {
    let of_round = |branch: &str| state.kept.rounds.iter().any(|on| on.branch == branch);
    let has_pr = |branch: &str| {
        let mut prs = scene.snapshot.prs.iter();
        prs.any(|pr| pr.head_branch == branch && !pr.from_fork)
    };
    for (number, steps) in state.steps.iter() {
        if scene.snapshot.issue(*number).is_some()
            || scene.busy.iter().any(|on| on.number == *number)
            || state.to_resume.contains(number)
        {
            continue;
        }
        let branches: BTreeSet<&String> =
            steps.iter().filter_map(|on| on.branch.as_ref()).collect();
        for branch in branches {
            if !desk.dealt_with(&(*number, branch.clone(), None))
                && !used.contains(branch.as_str())
                && !of_round(branch)
                && !has_pr(branch)
                && !still_to_do(scene, branch)
            {
                return Some((*number, branch.clone()));
            }
        }
    }
    None
}

/// Whether an issue that has not landed ran on the branch last.
fn still_to_do(scene: &Scene, branch: &str) -> bool {
    scene.snapshot.issues.iter().any(|issue| {
        let last = scene.log.get(&issue.number);
        !issue.landed && last.is_some_and(|step| step.branch.as_deref() == Some(branch))
    })
}

/// The branches that sessions work on now.
fn used_branches<'a>(scene: &Scene<'a>) -> HashSet<&'a str> {
    let mut used = HashSet::new();
    for on in scene.busy {
        used.extend(
            scene
                .log
                .get(&on.number)
                .and_then(|step| step.branch.as_deref()),
        );
        let prs = scene.snapshot.issue(on.number).into_iter();
        let prs = prs.flat_map(|issue| &issue.pull_requests);
        used.extend(prs.map(|pr| pr.head_branch.as_str()));
    }
    used
}

/// Whether nobody needs the branch of a merged PR any more: no newer PR has the same, and no
/// issue that is still to do ran on it last. One that landed stays open until its milestone's
/// PR merges, but nothing is left to do in its worktree.
fn left_over(scene: &Scene, pr: &PullRequest) -> bool {
    let newer = scene.snapshot.prs.iter().any(|other| {
        other.head_branch == pr.head_branch && !other.from_fork && other.number > pr.number
    });
    !newer && !still_to_do(scene, &pr.head_branch)
}

/// What lands next, or has to happen to an issue's PR before it can. `on`: also what the owner
/// did not say it for. `room`: another run may start.
fn land_next(scene: &Scene, desk: &Desk, on: bool, room: bool) -> Option<Next> {
    let kept: &Kept = scene.kept;
    let mut start = None;
    let free = |issue: &&Issue| !scene.busy.iter().any(|on| on.number == issue.number);
    for issue in scene.snapshot.issues.iter().filter(free) {
        let Some(pr) = open_pr(issue) else {
            continue;
        };
        let entry = kept.entry_of(issue);
        // Also when somebody commented since: the owner has to hear of that.
        let approved = kept.word_for(pr).is_some();
        if !(approved || on && kept.is_on(&entry)) {
            continue;
        }
        // While the round's own work is on, its branch stays as it is.
        let same = |other: &&Busy| other.entry == entry && !other.talking;
        if scene.busy.iter().any(|on| on.own && same(&on)) {
            continue;
        }
        let last = scene.log.get(&issue.number);
        let ours = last.is_some_and(|step| step.branch.as_ref() == Some(&pr.head_branch));
        if ours && pr.base_branch != issue.target {
            if !desk.failed.contains(&Task::Retarget(pr.number)) {
                return Some(Next::Retarget {
                    issue: issue.number,
                    pr: pr.number,
                    base: issue.target.clone(),
                });
            }
            continue;
        }
        let gate = landing::gate_for(issue, pr, scene);
        let listed = kept.item(issue.number, ItemKind::Look);
        if let Landing::Look(reason) = &gate {
            if listed.is_none_or(|item| item.reason != *reason) {
                return Some(Next::Note(Event::Look {
                    issue: issue.number,
                    title: issue.title.clone(),
                    reason: reason.clone(),
                }));
            }
            continue;
        }
        if listed.is_some() {
            return Some(Next::Note(Event::Fine {
                issue: issue.number,
            }));
        }
        let head = (pr.number, pr.head_commit.clone());
        let why = match gate {
            Landing::Land => {
                if !desk.refused.contains(&head) && !desk.failed.contains(&Task::Land(pr.number)) {
                    return Some(Next::Land(Box::new(issue.clone()), Box::new(pr.clone())));
                }
                continue;
            }
            Landing::UpdateBranch => "behind",
            Landing::Conflict => "conflict",
            // Red needs a session, also when the checks were waited for at this head before.
            Landing::Checks if pr.ci == CiStatus::Failure => "red",
            Landing::Checks => "checks",
            Landing::Undecided | Landing::Wait(_) | Landing::Look(_) => continue,
        };
        // Two at a time would only put each other behind again.
        let landing = scene.busy.iter().any(|on| on.landing && same(&on));
        let this = (head.0, head.1, why);
        if start.is_none() && room && !landing && !desk.landing.contains(&this) {
            let job = land_job(issue, entry, pr, approved);
            start = Some(Next::StartLanding(Box::new(job), this));
        }
    }
    start
}
