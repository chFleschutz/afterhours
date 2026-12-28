//! One issue's run: its worktree, the sessions, CI and the landing. A round's own work goes the
//! same way on the round's PR, with a finish session instead of implement and review.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::time::Instant;

use super::job::{
    CiNext, CiWait, Job, MAX_FIX_CI, Stage, Start, ci_next, ci_waits, claude_problem, gate_tries,
    implement_outcome, lacks_only_its_pr, start_of,
};
use super::prompts::{
    CONNECTED_PROMPT, LIMIT_RESET_PROMPT, LIVE_INTRO, NO_CONVERSATION, Tried, conflict_prompt,
    finish_prompt, fix_ci_prompt, gate_prompt, gave_up_comment, implement_again, implement_prompt,
    left_pr_body, marked_at_the_end, not_reviewed, question_of, recover_prompt, review_prompt,
    with_intro,
};
use super::worker::{RoundText, Worker, round_text, scene};
use super::{Listener, is_away, with_store};
use crate::clock::now_unix;
use crate::github::{CiStatus, Github, Issue, MergeState, NewPr, PrState, PullRequest};
use crate::landing::{self, Landing};
use crate::machine::{Coming, Place, Wait};
use crate::model::{Problem, Step};
use crate::picker::{NEEDS_DESIGN, open_pr};
use crate::runner::{self, Contract, End, Feed, Inbox, KillSignal, News, RunSpec, Runner};
use crate::state::{DriverState, Ending, Event, last_steps};
use crate::store::{GateRun, NewStep, Outcome, StepRecord, Store, gate_passed};
use crate::tools;
use crate::transcript;
use crate::worktree::{BranchState, Gate, GateEnd, Prepared, Workspace};

/// How often a PR is brought up to date or its checks are waited for before it lands, for each
/// issue that runs at the same time: every landing puts the others behind.
const MAX_ROUNDS: u32 = 3;
/// Reads that may find GitHub undecided about whether a PR can merge before its run ends. The
/// worker asks again later.
const MAX_UNDECIDED_READS: u32 = 3;
/// How often GitHub may say no to a read or a label before the run ends.
const MAX_REFUSALS: u32 = 3;
/// How often `git fetch` may fail while the rest of GitHub answers before the run ends: its two
/// halves can be down one without the other.
pub(super) const MAX_FETCHES: u32 = 10;
/// The least wait before a session that hit the usage limit again right after its reset.
const LIMIT_AGAIN_SECONDS: u64 = 5 * 60;
/// The wait for a usage limit that reported no reset time.
const LIMIT_RETRY_SECONDS: u64 = 30 * 60;
/// How often a session that ended without a word starts again before it counts as failed.
const MAX_SILENT: u32 = 3;
/// How often a session may find that Claude does not work although others got through to their
/// end meanwhile. Then it is not Claude.
const MAX_ALONE: u32 = 3;
/// How much of what the gate wrote the session that fixes it is told right away, in lines.
const GATE_END: usize = 200;
/// Why an implement step failed whose session was only waiting when its time was up.
pub(super) const HUNG: &str = "Its session waited until its time was up for something it had \
     started, and left no PR and no question";
/// The same for one that ended by itself.
pub(super) const NO_PR: &str = "Its session ended without a PR or a question";
/// The longest time between two looks for a commit that GitHub is about to make.
const UPDATE_LOOK: Duration = Duration::from_secs(3);

/// What every step of one run needs.
pub(super) struct Run {
    /// The issue, or the PR of a round's own work.
    pub number: u64,
    /// The round's branch, when this is its own work.
    pub own: Option<String>,
    pub branch: String,
    pub worktree: PathBuf,
    pub kill: KillSignal,
    /// The PR, once there is one.
    pub pr: Option<u64>,
    /// Keeps room on the PC until the first session is in the line.
    pub coming: Mutex<Option<Coming>>,
}

/// How a wait for green CI begins.
#[derive(Default)]
struct CiRound {
    /// The row of the first CI step, when it has one already.
    row: Option<(i64, u32)>,
    /// The fix-ci session to go on with before the first look at CI.
    fix: Option<Start>,
    /// The head before an update of the branch: the first wait looks only at a newer one.
    old_head: Option<String>,
    /// The PR was a draft until just now. What its checks said then is no answer: a workflow may
    /// skip its jobs on a draft, and begins them a moment after the PR is ready.
    was_draft: bool,
}

/// How the gate of a round's own work begins.
#[derive(Default)]
struct GateRound {
    /// The row of the first gate step, when it has one already.
    row: Option<(i64, u32)>,
    /// The session to go on with before the first run.
    fix: Option<Start>,
}

/// How the wait for CI ended when nothing is wrong with the issue.
enum Through {
    /// CI passed on this head. Without `checks` the repository runs none on such a PR.
    Passed { head: String, checks: bool },
    /// The PR merged meanwhile.
    Merged,
    /// The PR conflicts with its base: GitHub runs no checks before that is resolved.
    Conflict,
    /// The PR of a round has a head on which the gate has not passed.
    Moved,
}

/// What became of a round's PR once its text was written.
enum Refreshed {
    /// It is no draft. `was_draft`: until just now.
    Ready { was_draft: bool },
    /// Issues are missing, so it stays as it is, for this reason. `goes_on`: the driver can
    /// start some of them by itself.
    Partial { reason: String, goes_on: bool },
}

/// One turn of a session.
struct Turn {
    /// The session to go on with; `None` starts a new one.
    resume: Option<String>,
    prompt: String,
    /// The owner's words in the prompt, as long as the transcript does not have them.
    says: Vec<String>,
}

/// What an implement session left that ended well, but without a PR or a question.
struct Unfinished {
    session_id: Option<String>,
    /// Its last message.
    last: String,
    /// It did not end by itself: something it had started still ran.
    cut: bool,
    /// The issue as it is after the session.
    issue: Issue,
}

impl Unfinished {
    fn reason(&self) -> String {
        if self.cut { HUNG } else { NO_PR }.to_owned()
    }
}

impl Run {
    /// The room that is still kept for the first session.
    fn coming(&self) -> Option<Coming> {
        self.coming.lock().expect("lock poisoned").take()
    }
}

impl<G: Github, R: Runner, W: Workspace> Worker<G, R, W> {
    /// Takes one issue through its steps. One that fails after the owner's Stop was stopped.
    pub(super) async fn run_issue(
        &self,
        job: Job,
        kill: KillSignal,
        coming: Option<Coming>,
    ) -> Ending {
        let mut run = Run {
            number: job.issue.number,
            own: job.own.then(|| job.branch.clone()),
            worktree: self.workspace.path(&job.branch),
            branch: job.branch.clone(),
            kill,
            pr: None,
            coming: Mutex::new(coming),
        };
        let through = self.take_through(&mut run, job).await;
        let ending = through.unwrap_or_else(|ending| ending);
        let stopped = match ending {
            Ending::Killed => true,
            Ending::Failed(_) => run.kill.is_requested(),
            _ => false,
        };
        match run.pr {
            _ if !stopped => ending,
            Some(_) => self.stopped_between_steps(&run).await,
            None => Ending::Killed,
        }
    }

    /// Takes one issue through its worktree, its sessions, CI and the landing, from where its
    /// job begins. `Err` when it ends early.
    async fn take_through(&self, run: &mut Run, job: Job) -> Result<Ending, Ending> {
        // The first step's row comes before everything else, the claim included: whatever ends
        // the run, the run log knows that it began.
        let mut row = match job.row {
            Some(row) => Some(row),
            None if job.begin == Stage::Land => None,
            None => Some(self.open_row(run, job.begin.step()).await?),
        };
        run.worktree = match self.set_up(run, &job).await {
            Ok(worktree) => worktree,
            Err(ending) => {
                if job.begin == Stage::Land {
                    row = self.open_row(run, Step::Ci).await.ok();
                }
                return Err(self.ended_early(row, ending).await);
            }
        };
        if job.begin == Stage::Implement {
            let number = run.number;
            let command = self.config.settings.borrow().implement.clone();
            let command = command.as_deref();
            let mut fresh = implement_prompt(command, number, &run.branch, job.base.as_deref());
            if let Some(note) = &job.note {
                fresh.push_str("\n\n");
                fresh.push_str(note);
            }
            self.implement(run, &job, row.take(), fresh).await?;
        }
        let pr = match &run.own {
            Some(_) => run.number,
            None => match self.pr_of(run, row.is_some()).await {
                Ok(pr) => pr,
                Err(ending) => return Err(self.ended_early(row, ending).await),
            },
        };
        run.pr = Some(pr);
        if run.own.is_some() {
            let mut gate = GateRound::default();
            let mut round = CiRound::default();
            match job.begin {
                Stage::Finish => {
                    let command = self.gate_command();
                    let fresh = finish_prompt(pr, job.handed_back, command.as_deref());
                    let comments = job.issue.comment_count;
                    self.finish(run, pr, comments, row.take(), start_of(&job, fresh))
                        .await?;
                }
                Stage::Gate => {
                    if job.session.is_some() {
                        let fresh = self.gate_fix(run, row).await;
                        gate.fix = Some(start_of(&job, fresh));
                    }
                    gate.row = row;
                }
                _ => round = first_round(row, start_of(&job, fix_ci_prompt(pr, false))),
            }
            return self.make_ready(run, pr, gate, round).await;
        }
        if job.begin <= Stage::Review {
            let fresh = review_prompt(pr, job.handed_back);
            let start = match job.begin {
                Stage::Review => start_of(&job, fresh),
                _ => Start::Fresh(fresh),
            };
            self.review(run, row.take(), start).await?;
        }
        let mut waited = None;
        if job.begin <= Stage::Ci {
            let round = match job.begin {
                Stage::Ci => first_round(row, start_of(&job, fix_ci_prompt(pr, job.handed_back))),
                _ => CiRound::default(),
            };
            if let Through::Passed { head, checks } = self.ci(run, pr, round).await?
                && !checks
            {
                waited = Some(head);
            }
        }
        self.land(run, pr, waited).await
    }

    /// Claims the job's issue, when no session will, and gets its worktree ready.
    async fn set_up(&self, run: &Run, job: &Job) -> Result<PathBuf, Ending> {
        let number = run.number;
        if job.claim {
            let owner = &self.config.owner;
            let assign = || self.github.assign(number, owner);
            self.insist(run, "GitHub did not assign it to you", assign)
                .await?;
        }
        let mut fetches = 0;
        loop {
            // It was renamed, or its drive is away. The app shows that as the project's problem.
            if !self.workspace.is_there() {
                self.pause(run, "Waits for the project's folder").await?;
                continue;
            }
            let kill = run.kill.clone();
            let prepared = self
                .workspace
                .prepare(number, &job.branch, &job.from, kill)
                .await;
            let error = match prepared {
                Ok(Prepared::Ready(worktree)) => return Ok(worktree),
                Ok(Prepared::Killed) => return Err(Ending::Killed),
                Err(error) => error,
            };
            tracing::warn!(issue = number, "cannot make its worktree: {error:#}");
            if !self.workspace.is_there() {
                continue;
            }
            // Git needs the network, and so may the setup command: what they cannot do while
            // GitHub is away is no failure.
            let look = self.sight.look().await;
            if !look.is_err_and(|error| is_away(&error)) {
                fetches += 1;
                if !is_fetch(&error) || fetches >= MAX_FETCHES {
                    return Err(Ending::Failed(format!(
                        "Its worktree could not be made: {error:#}"
                    )));
                }
            }
            self.pause(run, "Waits for GitHub").await?;
        }
    }

    /// Ends the step whose session or CI wait never began.
    async fn ended_early(&self, row: Option<(i64, u32)>, ending: Ending) -> Ending {
        if let Some((row, _)) = row {
            let outcome = match ending {
                Ending::Killed => Outcome::Killed,
                Ending::Done => Outcome::Done,
                _ => Outcome::Failed,
            };
            self.end_row(row, outcome).await;
        }
        ending
    }

    /// The owner's Stop came between two steps. The run log says so, or the PR they stopped
    /// would land. One that a step ended with is in it already.
    async fn stopped_between_steps(&self, run: &Run) -> Ending {
        let number = run.number;
        let steps = with_store(&self.store, move |store| store.steps_for_issue(number)).await;
        let last = steps.ok().and_then(|mut steps| steps.pop()?.outcome);
        if last != Some(Outcome::Killed)
            && let Ok((row, _)) = self.open_row(run, Step::Ci).await
        {
            self.end_row(row, Outcome::Killed).await;
        }
        Ending::Killed
    }

    // --- The steps ---

    /// Implement: a session runs the project's implement command (`fresh` is a new one's prompt),
    /// then GitHub says how it went. When there is neither a PR nor a question although the session
    /// ended well, the driver opens the PR if only that is missing, else the session goes on once.
    /// `row` is the step's row in the run log and its attempt, when it has one.
    async fn implement(
        &self,
        run: &Run,
        job: &Job,
        row: Option<(i64, u32)>,
        fresh: String,
    ) -> Result<(), Ending> {
        let on = self.row(run, Step::Implement, row).await?;
        let again = implement_again(&fresh);
        let start = start_of(job, fresh);
        let Some(left) = self.implement_turn(run, job, on, start).await? else {
            return Ok(());
        };
        let base = job.base.as_ref().unwrap_or(&left.issue.target);
        let work = self.work_on(run, base).await;
        let default = self.sight.default_branch();
        let whole = |work| lacks_only_its_pr(job, &default, left.cut, work);
        let mut only_pr = work.as_ref().is_some_and(whole);
        let mut closed = None;
        if only_pr {
            let look = || self.github.closed_pr(&run.branch);
            let what = "GitHub did not say whether it had a PR";
            match self.insist(run, what, look).await {
                Ok(found) => closed = found,
                Err(Ending::Failed(_)) if !run.kill.is_requested() => only_pr = false,
                Err(_) => return Err(self.ended_early(Some(on), Ending::Killed).await),
            }
        }
        // One that was closed is not opened again over the head of who closed it.
        if only_pr && closed.is_none() {
            return match self.open_left_pr(run, &left, base).await {
                Ok(None) => {
                    self.end_row(on.0, Outcome::Done).await;
                    Err(closed_meanwhile(run))
                }
                Ok(Some(pr)) => {
                    tracing::info!(issue = run.number, pr, "opened the PR its session did not");
                    self.end_row(on.0, Outcome::Done).await;
                    self.claim(run, &left.issue).await;
                    Ok(())
                }
                Err(Ending::Failed(reason)) if !run.kill.is_requested() => {
                    Err(self.give_up(run, on.0, reason, &Tried::OpenPr, base).await)
                }
                Err(_) => Err(self.ended_early(Some(on), Ending::Killed).await),
            };
        }
        let there = self.runner.can_resume_in(&run.worktree);
        let Some(session_id) = left.session_id.clone().filter(|_| there.is_ok()) else {
            let reason = left.reason();
            return Err(self.give_up(run, on.0, reason, &Tried::Nothing, base).await);
        };
        tracing::info!(issue = run.number, cut = left.cut, "its session goes on");
        let start = Start::Resume {
            session_id,
            prompt: recover_prompt(
                run.number,
                &run.branch,
                base,
                left.cut,
                work.as_ref(),
                closed,
            ),
            fresh: again,
        };
        let Some(left) = self.implement_turn(run, job, on, start).await? else {
            return Ok(());
        };
        let reason = left.reason();
        Err(self.give_up(run, on.0, reason, &Tried::Resume, base).await)
    }

    /// Runs an implement session to its end and reads on GitHub what came of it. `Some`, with step
    /// row `on` still open, when it ended well but left neither a PR nor a question.
    async fn implement_turn(
        &self,
        run: &Run,
        job: &Job,
        on: (i64, u32),
        start: Start,
    ) -> Result<Option<Unfinished>, Ending> {
        let (row, attempt) = on;
        let session = self
            .session(run, Step::Implement, row, attempt, start)
            .await?;
        let error = self.session_error(row, Step::Implement, &session).await?;
        let after = match self.read(run).await {
            Ok(after) => after,
            Err(ending) => return Err(self.ended_early(Some(on), ending).await),
        };
        let Some(after) = after.issue(run.number) else {
            self.end_row(row, Outcome::Done).await;
            return Err(closed_meanwhile(run));
        };
        let comments_before = job.issue.comment_count;
        let outcome = implement_outcome(comments_before, &after);
        match outcome {
            Outcome::Done => {
                self.end_row(row, outcome).await;
                self.claim(run, &after).await;
                Ok(None)
            }
            Outcome::Stopped => {
                self.end_row(row, outcome).await;
                if !after.has_label(NEEDS_DESIGN)
                    && let Err(error) = self.add_needs_design(run.number).await
                {
                    return Err(Ending::Failed(format!(
                        "It has a question on GitHub, but the label {NEEDS_DESIGN} is missing: \
                         {error:#}"
                    )));
                }
                let new = after.comment_count.saturating_sub(comments_before);
                Err(Ending::Stopped(self.question(run.number, Some(new)).await))
            }
            // The Stop may have come while GitHub was read.
            Outcome::Failed | Outcome::Killed if run.kill.is_requested() => {
                Err(self.ended_early(Some(on), Ending::Killed).await)
            }
            Outcome::Failed | Outcome::Killed => match (error, session.end) {
                // Its PR is merged into the round's branch already.
                (None, End::Completed { .. }) if after.landed => {
                    self.end_row(row, Outcome::Done).await;
                    Err(closed_meanwhile(run))
                }
                (None, End::Completed { last, cut, .. }) => Ok(Some(Unfinished {
                    session_id: session.session_id,
                    last,
                    cut,
                    issue: after,
                })),
                (error, _) => {
                    self.end_row(row, Outcome::Failed).await;
                    let why = error.unwrap_or_else(|| "it did not end".to_owned());
                    Err(Ending::Failed(format!("Its session failed: {why}")))
                }
            },
        }
    }

    /// The assignee says whose turn it is: without one, the owner has handed the issue back.
    async fn claim(&self, run: &Run, issue: &Issue) {
        if issue.assignees.is_empty() {
            let assign = || self.github.assign(run.number, &self.config.owner);
            let _ = self.insist(run, "", assign).await;
        }
    }

    /// What is on the run's branch and in its worktree. `None` when git cannot say.
    async fn work_on(&self, run: &Run, base: &str) -> Option<BranchState> {
        let work = self.workspace.branch_state(&run.branch, base).await;
        work.inspect_err(|error| {
            tracing::warn!(issue = run.number, "cannot read its branch: {error:#}");
        })
        .ok()
    }

    /// Pushes the run's branch and opens the PR that its session did not. `None` when the issue was
    /// closed or merged meanwhile: that may take long while GitHub is away.
    async fn open_left_pr(
        &self,
        run: &Run,
        left: &Unfinished,
        base: &str,
    ) -> Result<Option<u64>, Ending> {
        let push = || async {
            let kill = run.kill.clone();
            let Err(error) = self.workspace.push(&run.branch, kill).await else {
                return Ok(());
            };
            // Git does not say whether GitHub is away or refuses. A read of GitHub does.
            match self.sight.look().await {
                Err(away) if is_away(&away) => Err(away),
                _ => Err(error),
            }
        };
        self.insist(run, "Its branch could not be pushed", push)
            .await?;
        let new = NewPr {
            head: run.branch.clone(),
            base: base.to_owned(),
            title: left.issue.title.clone(),
            body: left_pr_body(run.number, &left.last),
            draft: false,
        };
        let open = || async {
            // An earlier try may have got through without its answer.
            let state = self.sight.look().await?;
            let Some(issue) = state.issue(run.number) else {
                return Ok(None);
            };
            match open_pr(&issue) {
                Some(pr) => Ok(Some(pr.number)),
                None if issue.landed => Ok(None),
                None => {
                    if let Some(pr) = self.github.closed_pr(&run.branch).await? {
                        anyhow::bail!("PR #{pr} from its branch was closed meanwhile");
                    }
                    if run.kill.is_requested() {
                        anyhow::bail!("stopped");
                    }
                    self.github.create_pr(&new).await.map(Some)
                }
            }
        };
        self.insist(run, "GitHub did not open its PR", open).await
    }

    /// Fails implement step `row`, whose session left neither a PR nor a question, and says so on
    /// the issue.
    async fn give_up(
        &self,
        run: &Run,
        row: i64,
        reason: String,
        tried: &Tried,
        base: &str,
    ) -> Ending {
        let work = self.work_on(run, base).await;
        if run.kill.is_requested() {
            self.end_row(row, Outcome::Killed).await;
            return Ending::Killed;
        }
        // First: after a restart from here on it has failed, and no session goes on with it.
        self.end_row(row, Outcome::Failed).await;
        let text = gave_up_comment(&reason, tried, &run.branch, base, work.as_ref());
        // How often the issue had this comment before the first try, from an earlier failure.
        let before = OnceLock::new();
        let comment = || async {
            // An earlier try may have got through without its answer.
            let comments = self.github.recent_comments(run.number).await?;
            let same = comments.iter().filter(|comment| comment.body == text);
            let same = same.count();
            if same > *before.get_or_init(|| same) {
                return Ok(());
            }
            self.github.comment(run.number, &text).await
        };
        // Without the comment it has failed all the same.
        let _ = self
            .insist(run, "cannot comment on the issue", comment)
            .await;
        Ending::Failed(reason)
    }

    /// Without the label the driver would take the issue again before its question is
    /// answered.
    pub(super) async fn add_needs_design(&self, number: u64) -> anyhow::Result<()> {
        let mut refusals = 0;
        loop {
            let Err(error) = self.github.add_label(number, NEEDS_DESIGN).await else {
                self.shared.outdated();
                return Ok(());
            };
            tracing::warn!(issue = number, "cannot add {NEEDS_DESIGN}: {error:#}");
            refusals += u32::from(!is_away(&error));
            if refusals >= MAX_REFUSALS {
                return Err(error);
            }
            tokio::time::sleep(self.config.interval).await;
        }
    }

    /// Review: a session runs the review skill on the PR.
    async fn review(&self, run: &Run, row: Option<(i64, u32)>, start: Start) -> Result<(), Ending> {
        let (row, attempt) = self.row(run, Step::Review, row).await?;
        let outcome = self.session(run, Step::Review, row, attempt, start).await?;
        let error = match self.session_error(row, Step::Review, &outcome).await? {
            Some(error) => Some(format!("Its review failed: {error}")),
            None => not_reviewed(&outcome.end).map(|why| format!("It was not reviewed: {why}")),
        };
        if let Some(error) = error {
            self.end_row(row, Outcome::Failed).await;
            return Err(Ending::Failed(error));
        }
        self.end_row(row, Outcome::Done).await;
        Ok(())
    }

    /// The last session on a round's PR. It asks on the PR when only the owner can decide.
    async fn finish(
        &self,
        run: &Run,
        pr: u64,
        comments_before: u32,
        row: Option<(i64, u32)>,
        start: Start,
    ) -> Result<(), Ending> {
        let (row, attempt) = self.row(run, Step::Finish, row).await?;
        let outcome = self.session(run, Step::Finish, row, attempt, start).await?;
        let error = self.session_error(row, Step::Finish, &outcome).await?;
        let after = match self.read(run).await {
            Ok(after) => after,
            Err(ending) => return Err(self.ended_early(Some((row, attempt)), ending).await),
        };
        let Some(found) = open_in(&after, pr) else {
            self.end_row(row, Outcome::Done).await;
            return Err(closed_meanwhile(run));
        };
        if found.has_label(NEEDS_DESIGN) {
            self.end_row(row, Outcome::Stopped).await;
            let now = u32::try_from(found.comment_authors.len()).unwrap_or(u32::MAX);
            let new = now.saturating_sub(comments_before);
            return Err(Ending::Stopped(self.question(pr, Some(new)).await));
        }
        if let Some(error) = error {
            self.end_row(row, Outcome::Failed).await;
            return Err(Ending::Failed(format!("The last session failed: {error}")));
        }
        self.end_row(row, Outcome::Done).await;
        Ok(())
    }

    /// Brings a round's PR from the end of its session to where the owner can merge it: its
    /// text is up to date, the project's gate passed on it, it is no draft and CI passes on it.
    /// While issues are missing it stays a draft, and the owner has to take it as it is.
    async fn make_ready(
        &self,
        run: &Run,
        pr: u64,
        mut gate: GateRound,
        mut round: CiRound,
    ) -> Result<Ending, Ending> {
        let mut resolved = false;
        loop {
            if self.is_gated(run)
                && let Some(start) = round.fix.take()
            {
                // The gate runs on what this session pushes.
                let (row, attempt) = self.row(run, Step::Ci, round.row.take()).await?;
                self.fix_ci(run, pr, row, attempt, start, None).await?;
            }
            if self.is_gated(run) || gate.row.is_some() {
                self.pass_gate(run, pr, &mut gate, &mut round).await?;
            }
            // Also after a restart: it may have come right before this.
            round.was_draft = match self.refresh(run, pr).await? {
                Refreshed::Ready { was_draft } => was_draft,
                Refreshed::Partial { reason, goes_on } => {
                    if let Some(start) = round.fix.take() {
                        let (row, attempt) = self.row(run, Step::Ci, round.row.take()).await?;
                        self.fix_ci(run, pr, row, attempt, start, None).await?;
                        continue;
                    }
                    // Nobody waits for the checks of a draft, but a conflict would begin the own
                    // work again and again.
                    let Some(head) = self.mergeable_head(run, pr).await? else {
                        if resolved {
                            return Err(self.unresolved(run, pr).await);
                        }
                        resolved = true;
                        round.fix = Some(Start::Fresh(conflict_prompt(pr)));
                        continue;
                    };
                    self.drop_row(round.row.take()).await;
                    if self.is_gated(run) {
                        let state = self.read(run).await?;
                        if gate_passed(steps_in(&state, pr), &head) != Some(true) {
                            // Somebody pushed meanwhile.
                            continue;
                        }
                    }
                    let branch = run.branch.clone();
                    if goes_on {
                        // Not the owner's turn yet: the own work comes again once nothing can
                        // start any more.
                        self.publish(Event::Unfinished { branch }).await;
                        return Ok(Ending::Done);
                    }
                    self.publish(Event::Finished { branch, head }).await;
                    return Ok(Ending::Look(reason));
                }
            };
            match self.ci(run, pr, std::mem::take(&mut round)).await? {
                Through::Passed { .. } | Through::Merged => return Ok(Ending::Done),
                Through::Moved => {}
                Through::Conflict if resolved => return Err(self.unresolved(run, pr).await),
                Through::Conflict => {
                    tracing::info!(pr, "the round's PR conflicts");
                    resolved = true;
                    round.fix = Some(Start::Fresh(conflict_prompt(pr)));
                }
            }
        }
    }

    /// The head of a round's branch, or `None` when its PR conflicts. While GitHub has not worked
    /// that out it gets a moment.
    async fn mergeable_head(&self, run: &Run, pr: u64) -> Result<Option<String>, Ending> {
        let started = Instant::now();
        let moment = self.config.interval.min(self.config.no_checks_grace);
        loop {
            let state = self.read(run).await?;
            let Some(found) = open_in(&state, pr) else {
                return Err(closed_meanwhile(run));
            };
            let waited = started.elapsed() >= moment;
            match found.merge_state {
                MergeState::Dirty if waited => return Ok(None),
                // Right after a push GitHub may still speak of the commit before.
                MergeState::Dirty | MergeState::Unknown if !waited => {}
                _ => return Ok(Some(head_of(&state, run, &found))),
            }
            self.wait(run, moment).await?;
        }
    }

    // --- The gate ---

    fn gate_command(&self) -> Option<String> {
        self.config.settings.borrow().gate.clone()
    }

    /// Whether the gate has to pass on what this run leads to.
    fn is_gated(&self, run: &Run) -> bool {
        run.own.is_some() && self.gate_command().is_some()
    }

    /// Runs the project's gate on the head of the round's PR, unless it passed there. After a
    /// failure a session gets to fix it, at most [`MAX_FIX_CI`] times in one own work. Each run,
    /// with the session after it, is one step.
    async fn pass_gate(
        &self,
        run: &Run,
        pr: u64,
        gate: &mut GateRound,
        round: &mut CiRound,
    ) -> Result<(), Ending> {
        loop {
            if let Some(start) = gate.fix.take() {
                let on = self.row(run, Step::Gate, gate.row.take()).await?;
                self.fix_gate(run, pr, on, start).await?;
                continue;
            }
            let state = match self.read(run).await {
                Ok(state) => state,
                Err(ending) => return Err(self.ended_early(gate.row.take(), ending).await),
            };
            let Some(found) = open_in(&state, pr) else {
                let ending = closed_meanwhile(run);
                return Err(self.ended_early(gate.row.take(), ending).await);
            };
            let head = head_of(&state, run, &found);
            let passed = gate_passed(steps_in(&state, pr), &head) == Some(true);
            let Some(command) = self.gate_command().filter(|_| !passed) else {
                self.drop_row(gate.row.take()).await;
                return Ok(());
            };
            // It would stand before the gate, as a wait that never was.
            self.drop_row(round.row.take()).await;
            let on = self.row(run, Step::Gate, gate.row.take()).await?;
            let ended = self.run_gate(run, on, command, head).await?;
            tracing::info!(
                pr,
                passed = ended.passed(),
                took = ended.took,
                "ran the gate"
            );
            if ended.passed() {
                self.end_row(on.0, Outcome::Done).await;
                return Ok(());
            }
            // The owner reads there what failed, also while a session is at it.
            if let Err(ending) = self.write_round(run, pr).await {
                return Err(self.ended_early(Some(on), ending).await);
            }
            let steps = with_store(&self.store, move |store| store.steps_for_issue(pr)).await;
            if gate_tries(&steps.map_err(log_failed)?, on.0) >= MAX_FIX_CI {
                self.end_row(on.0, Outcome::Failed).await;
                let why = ended.failure();
                return Err(Ending::Failed(format!("The gate failed ({why})")));
            }
            let start = Start::Fresh(self.gate_fix(run, Some(on)).await);
            self.fix_gate(run, pr, on, start).await?;
        }
    }

    /// One run of the gate `command` on commit `head`, which its step `row` records. `Err`, with
    /// the row ended, when it did not get to its end.
    async fn run_gate(
        &self,
        run: &Run,
        (row, attempt): (i64, u32),
        command: String,
        head: String,
    ) -> Result<GateRun, Ending> {
        let gate = Gate {
            pr: run.number,
            attempt,
            branch: run.branch.clone(),
            head: head.clone(),
            command: command.clone(),
        };
        let mut this = GateRun {
            command,
            head,
            took: None,
            exit_code: None,
        };
        self.publish(Event::Step {
            issue: run.number,
            step: Step::Gate,
            at: now_unix(),
            transcript: Some(transcript::gate_log(attempt)),
            now: None,
        })
        .await;
        let fail = async |why: String| {
            self.end_row(row, Outcome::Failed).await;
            Err(Ending::Failed(why))
        };
        let mut fetches = 0;
        let why = loop {
            let Some(place) = self.place(run).await else {
                return Err(self.ended_early(Some((row, attempt)), Ending::Killed).await);
            };
            let began = this.clone();
            self.log(move |store| store.set_gate(row, &began)).await;
            let started = Instant::now();
            let ended = self.workspace.run_gate(&gate, run.kill.clone()).await;
            drop(place);
            let why = match ended {
                Ok(GateEnd::Killed) => {
                    return Err(self.ended_early(Some((row, attempt)), Ending::Killed).await);
                }
                Ok(GateEnd::Refused(why)) => {
                    return fail(format!("{why}, so the gate did not run")).await;
                }
                Ok(end) => {
                    this.took = Some(started.elapsed().as_secs());
                    this.exit_code = match end {
                        GateEnd::Exited(code) => Some(code),
                        _ => None,
                    };
                    let ended = this.clone();
                    let kept = move |store: &mut Store| store.set_gate(row, &ended);
                    // Without its result it would run again and again.
                    match with_store(&self.store, kept).await {
                        Ok(()) => return Ok(this),
                        Err(error) => return Err(log_failed(error)),
                    }
                }
                Err(error) if !self.workspace.is_there() => {
                    tracing::warn!(pr = run.number, "cannot run the gate: {error:#}");
                    "Waits for the project's folder"
                }
                Err(error) => {
                    tracing::warn!(pr = run.number, "cannot run the gate: {error:#}");
                    // Git needs the network to bring the worktree up to date.
                    let look = self.sight.look().await;
                    if !look.is_err_and(|error| is_away(&error)) {
                        fetches += 1;
                        if !is_fetch(&error) || fetches >= MAX_FETCHES {
                            break format!("The gate did not run: {error:#}");
                        }
                    }
                    "Waits for GitHub"
                }
            };
            if let Err(ending) = self.pause(run, why).await {
                return Err(self.ended_early(Some((row, attempt)), ending).await);
            }
        };
        fail(why).await
    }

    /// What the session is told that fixes what the gate found in step `row`.
    async fn gate_fix(&self, run: &Run, row: Option<(i64, u32)>) -> String {
        let number = run.number;
        let steps = with_store(&self.store, move |store| store.steps_for_issue(number)).await;
        let steps = steps.unwrap_or_default();
        let step = steps
            .iter()
            .find(|step| Some(step.id) == row.map(|(id, _)| id));
        let Some((step, gate)) = step.and_then(|step| Some((step, step.gate.as_ref()?))) else {
            return fix_ci_prompt(number, false);
        };
        let name = transcript::gate_log(step.attempt);
        let log = transcript::path(&self.config.data_dir, number, &name);
        let end = transcript::tail(&log, GATE_END).await;
        let end = end.unwrap_or_else(|error| format!("(it cannot be read: {error})"));
        gate_prompt(number, gate, &log, &end)
    }

    /// The session that fixes what the gate found, in the same step. One that leaves the PR's
    /// head where it was pushed no fix, which ends the own work.
    async fn fix_gate(
        &self,
        run: &Run,
        pr: u64,
        (row, attempt): (i64, u32),
        start: Start,
    ) -> Result<(), Ending> {
        let outcome = self.session(run, Step::Gate, row, attempt, start).await?;
        if let Some(error) = self.session_error(row, Step::Gate, &outcome).await? {
            self.end_row(row, Outcome::Failed).await;
            return Err(Ending::Failed(format!(
                "The session that fixes the gate failed: {error}"
            )));
        }
        let after = match self.read(run).await {
            Ok(after) => after,
            Err(ending) => return Err(self.ended_early(Some((row, attempt)), ending).await),
        };
        let step = steps_in(&after, pr).iter().find(|step| step.id == row);
        if let Some(gate) = step.and_then(|step| step.gate.as_ref())
            && let Some(found) = open_in(&after, pr)
            && head_of(&after, run, &found) == gate.head
        {
            self.end_row(row, Outcome::Failed).await;
            return Err(Ending::Failed(format!(
                "The gate failed ({}), and the session found no fix: see the PR's comments",
                gate.failure()
            )));
        }
        self.end_row(row, Outcome::Done).await;
        Ok(())
    }

    /// Forgets a step in which nothing happened: it would look as if it had passed.
    async fn drop_row(&self, row: Option<(i64, u32)>) {
        if let Some((row, _)) = row {
            self.log(move |store| store.drop_step(row)).await;
        }
    }

    // --- A round's PR ---

    /// Writes what is in the round into its PR.
    async fn write_round(&self, run: &Run, pr: u64) -> Result<(PullRequest, RoundText), Ending> {
        self.note_commits(&run.branch, run.kill.clone()).await;
        let state = self.read(run).await?;
        let Some(found) = open_in(&state, pr) else {
            return Err(closed_meanwhile(run));
        };
        let branch = &run.branch;
        let Some(text) = round_text(&state, branch, &self.config.owner, &found.body) else {
            return Err(closed_meanwhile(run));
        };
        if !text.is_on(&found) {
            let write = || self.write_text(&found, &text);
            self.insist(run, "GitHub did not take the PR's new text", write)
                .await?;
        }
        Ok((found, text))
    }

    /// Writes what is in the round into its PR, and makes that ready unless issues are missing.
    async fn refresh(&self, run: &Run, pr: u64) -> Result<Refreshed, Ending> {
        let (found, text) = self.write_round(run, pr).await?;
        if let Some(partial) = text.waits {
            return Ok(Refreshed::Partial {
                reason: partial.reason(),
                goes_on: text.goes_on,
            });
        }
        if found.draft {
            let ready = || self.github.mark_ready(pr);
            self.insist(run, "GitHub did not make the PR ready", ready)
                .await?;
        }
        Ok(Refreshed::Ready {
            was_draft: found.draft,
        })
    }

    /// CI: wait for CI on the PR's head commit; red starts a fix-ci session, at most
    /// [`super::job::MAX_FIX_CI`] times, counted from the run log, so a restart gives no new
    /// ones. Each wait (with its fix-ci session) is one step. With a gate, a round's PR goes back
    /// to it after each such session.
    async fn ci(&self, run: &Run, pr: u64, mut round: CiRound) -> Result<Through, Ending> {
        loop {
            let (row, attempt) = self.row(run, Step::Ci, round.row.take()).await?;
            if let Some(start) = round.fix.take() {
                self.fix_ci(run, pr, row, attempt, start, None).await?;
                if self.is_gated(run) {
                    return Ok(Through::Moved);
                }
                continue;
            }
            self.publish(Event::Step {
                issue: run.number,
                step: Step::Ci,
                at: now_unix(),
                transcript: None,
                now: Some("Waits for CI".to_owned()),
            })
            .await;
            let old_head = round.old_head.take();
            let was_draft = std::mem::take(&mut round.was_draft);
            let wait = self
                .wait_for_ci(run, pr, old_head.as_deref(), was_draft)
                .await;
            let number = run.number;
            let steps = with_store(&self.store, move |store| store.steps_for_issue(number)).await;
            let steps = steps.map_err(log_failed)?;
            match ci_next(wait, ci_waits(&steps, row)) {
                CiNext::Passed { head, .. }
                    if self.is_gated(run) && gate_passed(&steps, &head) != Some(true) =>
                {
                    // Somebody pushed, or GitHub still speaks of the commit before.
                    self.drop_row(Some((row, attempt))).await;
                    let moment = self.config.interval.min(self.config.no_checks_grace);
                    self.wait(run, moment).await?;
                    return Ok(Through::Moved);
                }
                CiNext::Passed { head, checks } => {
                    if let Some(branch) = &run.own {
                        // Before the end of the step: a restart in between waits for CI again.
                        self.publish(Event::Finished {
                            branch: branch.clone(),
                            head: head.clone(),
                        })
                        .await;
                    }
                    self.end_row(row, Outcome::Done).await;
                    return Ok(Through::Passed { head, checks });
                }
                CiNext::Merged => {
                    self.end_row(row, Outcome::Done).await;
                    return Ok(Through::Merged);
                }
                CiNext::Conflict => {
                    self.end_row(row, Outcome::Done).await;
                    return Ok(Through::Conflict);
                }
                CiNext::Fail(reason) => {
                    self.end_row(row, Outcome::Failed).await;
                    return Err(Ending::Failed(reason));
                }
                CiNext::Killed => {
                    self.end_row(row, Outcome::Killed).await;
                    return Err(Ending::Killed);
                }
                CiNext::Fix { head } => {
                    let start = Start::Fresh(fix_ci_prompt(pr, false));
                    self.fix_ci(run, pr, row, attempt, start, Some(&head))
                        .await?;
                    if self.is_gated(run) {
                        return Ok(Through::Moved);
                    }
                }
            }
        }
    }

    /// One fix-ci session in CI step `row`. When `red_head` is known, a session that leaves
    /// the PR's head where it was pushed no fix, which ends the issue.
    async fn fix_ci(
        &self,
        run: &Run,
        pr: u64,
        row: i64,
        attempt: u32,
        start: Start,
        red_head: Option<&str>,
    ) -> Result<(), Ending> {
        let outcome = self.session(run, Step::Ci, row, attempt, start).await?;
        if let Some(error) = self.session_error(row, Step::Ci, &outcome).await? {
            self.end_row(row, Outcome::Failed).await;
            return Err(Ending::Failed(format!(
                "The session that fixes its checks failed: {error}"
            )));
        }
        if let Some(red_head) = red_head {
            let after = match self.read(run).await {
                Ok(after) => after,
                Err(ending) => return Err(self.ended_early(Some((row, attempt)), ending).await),
            };
            if open_in(&after, pr).is_some_and(|pr| pr.head_commit == red_head) {
                self.end_row(row, Outcome::Failed).await;
                return Err(Ending::Failed(
                    "Its checks are red, and the session found no fix: see the PR's comments"
                        .to_owned(),
                ));
            }
        }
        self.end_row(row, Outcome::Done).await;
        Ok(())
    }

    /// Looks at the PR at every read of GitHub until its head commit's CI is decided, it shows
    /// no checks for a while, it conflicts, it is merged or closed, or a kill comes. While its
    /// head is still `old_head` (an update not yet done), CI is not read. What it says about a PR
    /// that just `was_draft` counts only after a moment.
    async fn wait_for_ci(
        &self,
        run: &Run,
        pr: u64,
        old_head: Option<&str>,
        was_draft: bool,
    ) -> CiWait {
        let started = Instant::now();
        let mut kill = run.kill.clone();
        let mut polls = self.shared.polls.subscribe();
        loop {
            if kill.is_requested() {
                return CiWait::Killed;
            }
            polls.borrow_and_update();
            match self.current().await {
                // While GitHub is away the last read says nothing about how long CI takes.
                Ok(state) if state.read_error.is_some() => {}
                Ok(state) => {
                    let waited = started.elapsed();
                    if let Some(wait) = self.look_at_ci(&state, pr, old_head, was_draft, waited) {
                        if let CiWait::NoChecks { round, .. } = wait {
                            self.publish(Event::NoChecks { round }).await;
                        }
                        return wait;
                    }
                }
                Err(error) => tracing::warn!(issue = run.number, "cannot read CI: {error:#}"),
            }
            tokio::select! {
                _ = polls.changed() => {}
                () = kill.requested() => return CiWait::Killed,
            }
        }
    }

    /// What `state` says about CI on the PR after a wait of `waited`; `None` while it is open.
    fn look_at_ci(
        &self,
        state: &DriverState,
        pr: u64,
        old_head: Option<&str>,
        was_draft: bool,
        waited: Duration,
    ) -> Option<CiWait> {
        let snapshot = state.snapshot.as_ref()?;
        let Some(pr) = snapshot.pr(pr) else {
            return Some(CiWait::Closed);
        };
        match pr.state {
            PrState::Open => {}
            PrState::Merged => return Some(CiWait::Merged),
            PrState::Closed => return Some(CiWait::Closed),
        }
        let grace = self.config.no_checks_grace;
        if old_head == Some(&pr.head_commit) {
            return (waited >= grace).then_some(CiWait::Stale);
        }
        let head = pr.head_commit.clone();
        let moment = self.config.interval.min(grace);
        if pr.merge_state == MergeState::Dirty {
            // Right after a push GitHub may still speak of the commit before.
            return (waited >= moment).then_some(CiWait::Conflict);
        }
        // A repository without checks gets one more look, not the whole wait.
        let no_checks = state.kept.no_checks;
        let round = pr.base_branch != snapshot.repo.default_branch;
        let known = match round {
            true => no_checks.round,
            false => no_checks.default,
        };
        let grace = if known { moment } else { grace };
        match pr.ci {
            CiStatus::Success | CiStatus::Failure if was_draft && waited < moment => None,
            CiStatus::Success => Some(CiWait::Green { head }),
            CiStatus::Failure => Some(CiWait::Red { head }),
            CiStatus::None if waited >= grace => Some(CiWait::NoChecks { head, round }),
            CiStatus::None | CiStatus::Pending => None,
        }
    }

    /// The number of the issue's open PR. One that merges into another branch than it should
    /// is pointed at the right one: a session may take the default branch. One from another
    /// branch than the run's fails: its work is not in this worktree, so no session may go on
    /// with it here. `begun`: the next step is in the run log already.
    async fn pr_of(&self, run: &Run, begun: bool) -> Result<u64, Ending> {
        let state = self.read(run).await?;
        let Some(issue) = state.issue(run.number) else {
            return Err(closed_meanwhile(run));
        };
        let Some(pr) = open_pr(&issue) else {
            return match issue.landed {
                true => Err(closed_meanwhile(run)),
                false => Err(Ending::Failed("It has no open PR".to_owned())),
            };
        };
        if pr.head_branch != run.branch {
            if !begun {
                self.failed_step(run).await;
            }
            return Err(Ending::Failed(landing::from_elsewhere(pr, &run.branch)));
        }
        self.point(run, pr, &issue).await?;
        Ok(pr.number)
    }

    /// Makes `pr` merge into the branch its issue goes to. Whether that changed something.
    async fn point(&self, run: &Run, pr: &PullRequest, issue: &Issue) -> Result<bool, Ending> {
        let base = &issue.target;
        if pr.base_branch == *base {
            return Ok(false);
        }
        tracing::info!(issue = issue.number, pr = pr.number, %base, "retargeted");
        let what = format!("PR #{} does not merge into {base}", pr.number);
        let retarget = || self.github.retarget(pr.number, base);
        self.insist(run, &what, retarget).await?;
        Ok(true)
    }

    // --- The landing ---

    /// Lands the PR when the gate lets it through, updating a branch behind its base first (CI,
    /// with its fix-ci sessions, must pass again). Otherwise the PR waits: one into the default
    /// branch for the owner's merge. `waited`: the head that was seen to have no checks.
    async fn land(&self, run: &Run, pr: u64, mut waited: Option<String>) -> Result<Ending, Ending> {
        let mut rounds = 0;
        // Counts the most issues that ran at once: those that are through by now put this PR
        // behind too.
        let mut most = 0;
        let mut undecided = 0;
        let mut refusals = 0;
        let mut resolved = false;
        loop {
            // It does not wait for its checks any more.
            self.show(run.number, None);
            most = MAX_ROUNDS.saturating_mul(self.running()).max(most);
            let mut updated = false;
            // Until this round's merge or update is through, nothing else merges.
            let turn = self.shared.merging.lock().await;
            if run.kill.is_requested() {
                return Err(self.stopped_between_steps(run).await);
            }
            let mut state = match self.sight.look().await {
                Ok(state) => state,
                Err(error) => {
                    // The owner's Merge must not wait for this.
                    drop(turn);
                    refusals += u32::from(!is_away(&error));
                    if refusals >= MAX_REFUSALS {
                        return Err(unreadable(&error));
                    }
                    self.pause(run, "Waits for GitHub").await?;
                    continue;
                }
            };
            // One that is not there was closed, and there is nothing left to do.
            let (Some(issue), Some(found)) = (state.issue(run.number), open_in(&state, pr)) else {
                return Ok(closed_meanwhile(run));
            };
            // Reading GitHub took a while.
            if run.kill.is_requested() {
                return Err(self.stopped_between_steps(run).await);
            }
            if found.base_branch != issue.target {
                // The owner's Merge must not wait for this either.
                drop(turn);
                self.point(run, &found, &issue).await?;
                continue;
            }
            let approved = state.kept.word_for(&found).is_some();
            let of_base = state.snapshot.as_ref();
            let of_base = of_base.and_then(|read| read.branches.get(&found.base_branch));
            let base_head = of_base.map(|base| base.head.clone());
            // Its checks were waited for, whatever the driver saw on other PRs since.
            state.kept.no_checks.round |= waited.as_ref() == Some(&found.head_commit);
            let round = match self.gate(&state, &issue, &found) {
                Landing::Land => {
                    self.show(run.number, Some("Goes into its milestone".to_owned()));
                    match self.merge(run.number, &found).await {
                        Ok(true) => return Ok(Ending::Done),
                        Ok(false) => {
                            drop(turn);
                            self.pause(run, "Waits for GitHub").await?;
                            continue;
                        }
                        Err(error) if is_away(&error) => {
                            // It may have got through: look again.
                            drop(turn);
                            self.pause(run, "Waits for GitHub").await?;
                            continue;
                        }
                        Err(error) => {
                            self.failed_step(run).await;
                            return Err(Ending::Failed(format!(
                                "GitHub refused the merge: {error:#}"
                            )));
                        }
                    }
                }
                Landing::Look(reason) => return Ok(Ending::Look(reason)),
                Landing::Wait(reason) => {
                    tracing::info!(issue = run.number, pr, reason, "does not land");
                    return Ok(Ending::Done);
                }
                Landing::Undecided if undecided >= MAX_UNDECIDED_READS => {
                    let mut retry = self.shared.retry.lock().expect("lock poisoned");
                    retry.insert(run.number);
                    return Ok(Ending::Done);
                }
                Landing::Undecided => {
                    undecided += 1;
                    drop(turn);
                    self.pause(run, "Waits for GitHub").await?;
                    continue;
                }
                Landing::Conflict if resolved => return Err(self.unresolved(run, pr).await),
                Landing::Conflict => {
                    tracing::info!(issue = run.number, pr, "conflicts");
                    resolved = true;
                    CiRound {
                        fix: Some(Start::Fresh(conflict_prompt(pr))),
                        ..CiRound::default()
                    }
                }
                Landing::Checks | Landing::UpdateBranch if rounds >= most => {
                    self.failed_step(run).await;
                    return Err(Ending::Failed(format!(
                        "It fell behind {rounds} times while its checks ran"
                    )));
                }
                Landing::Checks => {
                    rounds += 1;
                    CiRound::default()
                }
                Landing::UpdateBranch => {
                    rounds += 1;
                    let head = &found.head_commit;
                    match self.github.update_branch(pr, head).await {
                        Ok(()) => {}
                        Err(error) if is_away(&error) => {
                            drop(turn);
                            self.pause(run, "Waits for GitHub").await?;
                            continue;
                        }
                        Err(error) => {
                            self.failed_step(run).await;
                            return Err(Ending::Failed(format!(
                                "GitHub did not bring its branch up to date: {error:#}"
                            )));
                        }
                    }
                    self.shared.outdated();
                    tracing::info!(issue = run.number, pr, "brought up to date");
                    updated = true;
                    CiRound {
                        old_head: Some(head.clone()),
                        ..CiRound::default()
                    }
                }
            };
            drop(turn);
            if updated
                && approved
                && let Some(base_head) = &base_head
            {
                self.carry_approval(run, pr, &found.head_commit, base_head)
                    .await?;
            }
            undecided = 0;
            match self.ci(run, pr, round).await? {
                Through::Passed {
                    head,
                    checks: false,
                } => waited = Some(head),
                Through::Passed { .. } | Through::Merged | Through::Conflict | Through::Moved => {}
            }
        }
    }

    /// The owner let `old_head` land, and the driver only asked GitHub to merge `base_head` into
    /// it: their word holds for that merge too. For any other new head it does not.
    async fn carry_approval(
        &self,
        run: &Run,
        pr: u64,
        old_head: &str,
        base_head: &str,
    ) -> Result<(), Ending> {
        let started = Instant::now();
        // GitHub answers before the merge is made.
        while started.elapsed() < self.config.no_checks_grace {
            match self.github.pr_now(pr).await {
                Ok(now) if now.head_commit == old_head => {}
                Ok(now) => {
                    if landing::is_update(&now, old_head, base_head) {
                        self.publish(Event::Carried {
                            pr,
                            from: old_head.to_owned(),
                            to: now.head_commit,
                        })
                        .await;
                    }
                    return Ok(());
                }
                Err(error) => tracing::warn!(issue = run.number, "cannot see it yet: {error:#}"),
            }
            let moment = self.config.interval.min(UPDATE_LOOK);
            self.wait(run, moment).await?;
        }
        Ok(())
    }

    pub(super) fn gate(&self, state: &DriverState, issue: &Issue, pr: &PullRequest) -> Landing {
        let log = last_steps(state);
        match scene(state, &self.config.owner, &log, &[]) {
            Some(scene) => landing::gate_for(issue, pr, &scene),
            None => Landing::Undecided,
        }
    }

    /// How many issues run now.
    fn running(&self) -> u32 {
        u32::try_from(self.shared.busy.borrow().len().max(1)).unwrap_or(u32::MAX)
    }

    /// Two sessions could not make the PR fit its base, or one could not twice.
    async fn unresolved(&self, run: &Run, pr: u64) -> Ending {
        self.failed_step(run).await;
        Ending::Failed(format!(
            "PR #{pr} has conflicts that the session could not resolve"
        ))
    }

    /// Records that something failed between two steps, so nothing lands over it.
    async fn failed_step(&self, run: &Run) {
        if let Ok((row, _)) = self.open_row(run, Step::Ci).await {
            self.end_row(row, Outcome::Failed).await;
        }
    }

    // --- Sessions ---

    /// Runs (or resumes) the session of step `row` to its end: shows the step, waits for a
    /// place on the PC, goes on after a usage limit and while `claude` cannot work, and records
    /// the session id. `Err` when `claude` could not start; the row is then ended as failed.
    async fn session(
        &self,
        run: &Run,
        step: Step,
        row: i64,
        attempt: u32,
        start: Start,
    ) -> Result<runner::Outcome, Ending> {
        let name = transcript::name(step, attempt);
        self.publish(Event::Step {
            issue: run.number,
            step,
            at: now_unix(),
            transcript: Some(name.clone()),
            now: None,
        })
        .await;
        // What the owner wrote goes to the issue's next session, whichever it is.
        let says = self.take_messages(run.number, row).await;
        let messages = with_intro(&says);
        let (resume, prompt, fresh) = match start {
            Start::Fresh(prompt) => (None, prompt.clone(), prompt),
            Start::Resume {
                session_id,
                prompt,
                fresh,
            } => (Some(session_id), prompt, fresh),
        };
        let fresh = fresh + &messages;
        if let Some(session_id) = &resume {
            self.record_session(row, session_id).await;
        }
        let mut turn = Turn {
            resume,
            prompt: prompt + &messages,
            says,
        };
        let mut silent = 0;
        // How often it found that Claude does not work, how often of these it was alone with
        // that, and how many sessions had got through by the last time.
        let (mut broke, mut alone, mut done) = (0, 0, None);
        // Whether a session has the owner's words.
        let mut began = false;
        loop {
            let killed = |session_id| runner::Outcome {
                session_id,
                end: End::Killed,
            };
            let Some(place) = self.place(run).await else {
                self.unread(row, began).await;
                return Ok(killed(turn.resume));
            };
            let spoke = Arc::new(AtomicBool::new(false));
            let result = self.turn(run, step, row, &name, &turn, &spoke).await;
            self.show(run.number, None);
            // The session may have pushed or commented.
            self.shared.outdated();
            let spoke = spoke.load(Ordering::SeqCst);
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    if self.is_claude_missing(run, &error) {
                        broke += 1;
                        self.cannot_work(run, place, tools::claude_missing(), broke);
                        continue;
                    }
                    self.unread(row, began).await;
                    self.end_row(row, Outcome::Failed).await;
                    return Err(Ending::Failed(format!("Claude did not start: {error:#}")));
                }
            };
            let failed = matches!(outcome.end, End::Failed { .. });
            if let Some(session_id) = &outcome.session_id {
                self.record_session(row, session_id).await;
                if spoke || !failed {
                    began = true;
                    self.log(move |store| store.clear_talked_to(row)).await;
                }
            }
            let session = outcome.session_id.clone();
            let again = match &outcome.end {
                End::Completed { .. } => {
                    place.done();
                    self.log(move |store| store.settle_told(row)).await;
                    return Ok(outcome);
                }
                End::UsageLimit { resets_at } => {
                    self.machine.limited(limit_ends(*resets_at));
                    drop(place);
                    // The session began: what it was told first is in it.
                    Some((session.is_some(), LIMIT_RESET_PROMPT))
                }
                End::Failed { error, .. }
                    if turn.resume.is_some() && error.contains(NO_CONVERSATION) =>
                {
                    tracing::warn!(issue = run.number, "claude no longer has the session");
                    turn = Turn {
                        resume: None,
                        prompt: fresh.clone() + &self.told_again(row).await,
                        // The transcript shows the owner's words already.
                        says: Vec::new(),
                    };
                    continue;
                }
                End::Failed { error, said, .. } => {
                    let problem = said.as_ref().and_then(claude_problem);
                    if let Some(problem) = problem {
                        let now = self.machine.done();
                        alone += u32::from(done.replace(now).is_some_and(|before| now > before));
                        broke += 1;
                        let waits = alone < MAX_ALONE;
                        if waits {
                            tracing::warn!(issue = run.number, spoke, "{error}");
                            self.cannot_work(run, place, problem, broke);
                        }
                        waits.then_some((spoke && session.is_some(), CONNECTED_PROMPT))
                    } else if !spoke && silent < MAX_SILENT {
                        tracing::warn!(issue = run.number, "claude said nothing: {error}");
                        silent += 1;
                        drop(place);
                        if self.wait(run, self.config.claude_again).await.is_err() {
                            self.unread(row, began).await;
                            return Ok(killed(session));
                        }
                        Some((false, CONNECTED_PROMPT))
                    } else {
                        None
                    }
                }
                End::TimedOut | End::Killed => None,
            };
            let Some((goes_on, prompt)) = again else {
                self.unread(row, began).await;
                return Ok(outcome);
            };
            let told = self.told_again(row).await;
            turn = match goes_on {
                true => Turn {
                    resume: session,
                    prompt: format!("{prompt}{told}"),
                    says: Vec::new(),
                },
                // It never began: the same again.
                false => Turn {
                    prompt: turn.prompt + &told,
                    says: Vec::new(),
                    ..turn
                },
            };
        }
    }

    /// Waits for a place on the PC, and shows why. `None` when a kill came first.
    async fn place(&self, run: &Run) -> Option<Place> {
        let place = self.machine.enter(&run.kill, |wait| {
            let why = match wait {
                Wait::Place => "Waits for a place",
                Wait::Limit(_) => "Waits for Claude's limit",
                Wait::Claude(_) => "Waits for Claude",
            };
            self.show(run.number, Some(why.to_owned()));
        });
        // It stands in the line now, which counts as much.
        drop(run.coming());
        let place = place.await;
        self.show(run.number, None);
        place
    }

    /// Runs one turn of a session that takes the owner's messages meanwhile. `spoke` says
    /// whether the assistant said anything.
    async fn turn(
        &self,
        run: &Run,
        step: Step,
        row: i64,
        name: &str,
        turn: &Turn,
        spoke: &Arc<AtomicBool>,
    ) -> anyhow::Result<runner::Outcome> {
        let inbox = Inbox::default();
        let listener = Listener {
            inbox: inbox.clone(),
            intro: LIVE_INTRO,
            row: Some(row),
        };
        let (number, nows, machine) = (run.number, self.nows.clone(), self.machine.clone());
        let spoke = Arc::clone(spoke);
        let spec = RunSpec {
            cwd: run.worktree.clone(),
            prompt: turn.prompt.clone(),
            says: turn.says.clone(),
            inbox,
            plugin_dir: self.config.plugin_dir.clone(),
            default_branch: self.sight.default_branch(),
            transcript: transcript::path(&self.config.data_dir, run.number, name),
            timeout: self.config.step_timeout,
            kill: run.kill.clone(),
            feed: Feed::new(move |news| match news {
                News::Now(now) => {
                    // Nobody listens once the project closes.
                    let _ = nows.send((number, Some(now)));
                }
                News::Used { five_hours, week } => machine.used(five_hours, week),
                News::Spoke => {
                    spoke.store(true, Ordering::SeqCst);
                    machine.works();
                }
            }),
            // Only of an implement session does GitHub show whether it ended too early.
            contract: (step == Step::Implement).then(|| Contract {
                issue: run.number,
                branch: run.branch.clone(),
            }),
        };
        let _line = self.shared.listen(run.number, listener);
        match &turn.resume {
            Some(session_id) => self.runner.resume(session_id, spec).await,
            None => self.runner.run(spec).await,
        }
    }

    /// The error that says that the `claude` program is not there. The worktree is.
    fn is_claude_missing(&self, run: &Run, error: &anyhow::Error) -> bool {
        let not_found = error.chain().any(|cause| {
            let cause = cause.downcast_ref::<std::io::Error>();
            cause.is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        });
        not_found && self.runner.can_resume_in(&run.worktree).is_ok()
    }

    /// Tells every project that `claude` cannot work now. `times` is how often this session
    /// found that so far. One of those in the line tries again after a while.
    fn cannot_work(&self, run: &Run, place: Place, problem: Problem, times: u32) {
        tracing::warn!(issue = run.number, "{}", problem.text);
        place.broke(problem, self.config.claude_again, times);
    }

    /// Gives the owner's words back for the issue's next session: those this one was told and
    /// may not have read, and all of them when it never `began`.
    async fn unread(&self, row: i64, began: bool) {
        self.log(move |store| match began {
            true => store.return_told(row),
            false => store.return_messages(row),
        })
        .await;
    }

    /// For a finished session: `Err` (with the row ended) when it was killed or timed out,
    /// else the error it failed with, if any. Whether the step failed is the caller's call.
    async fn session_error(
        &self,
        row: i64,
        step: Step,
        outcome: &runner::Outcome,
    ) -> Result<Option<String>, Ending> {
        match &outcome.end {
            End::Killed => {
                self.end_row(row, Outcome::Killed).await;
                Err(Ending::Killed)
            }
            End::TimedOut => {
                self.end_row(row, Outcome::Failed).await;
                Err(Ending::Failed(format!(
                    "Its {} session took too long",
                    transcript::step_name(step)
                )))
            }
            End::Failed { error, .. } => Ok(Some(error.clone())),
            End::Completed { .. } | End::UsageLimit { .. } => Ok(None),
        }
    }

    /// What the session of an issue or a PR asked in one of the `new` comments, if the driver
    /// can tell. A restart does not know how many are new: then only a marked one after the
    /// owner's last words counts.
    pub(super) async fn question(&self, number: u64, new: Option<u32>) -> Option<String> {
        let comments = match self.github.recent_comments(number).await {
            Ok(comments) => comments,
            Err(error) => {
                tracing::warn!(issue = number, "cannot read the question: {error:#}");
                return None;
            }
        };
        let new = match new {
            Some(new) => new as usize,
            None => marked_at_the_end(&comments),
        };
        question_of(&comments, &self.config.owner, new)
    }

    // --- GitHub, while it answers and while it does not ---

    /// GitHub as it is now. Waits while it is away; a no gets a few tries.
    async fn read(&self, run: &Run) -> Result<DriverState, Ending> {
        let mut refusals = 0;
        loop {
            let error = match self.sight.look().await {
                Ok(state) => return Ok(state),
                Err(error) => error,
            };
            refusals += u32::from(!is_away(&error));
            if refusals >= MAX_REFUSALS {
                return Err(unreadable(&error));
            }
            self.pause(run, "Waits for GitHub").await?;
        }
    }

    /// Does a write that may be done twice, again and again while GitHub is away. `what` says
    /// what went wrong when it refuses.
    pub(super) async fn insist<T, F>(
        &self,
        run: &Run,
        what: &str,
        write: impl Fn() -> F,
    ) -> Result<T, Ending>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        loop {
            match write().await {
                Ok(done) => {
                    self.shared.outdated();
                    return Ok(done);
                }
                Err(error) if is_away(&error) => self.pause(run, "Waits for GitHub").await?,
                Err(error) => {
                    tracing::warn!(issue = run.number, "{what}: {error:#}");
                    return Err(Ending::Failed(format!("{what}: {error:#}")));
                }
            }
        }
    }

    /// Waits for the time between two reads of GitHub and shows `why`. Others may begin
    /// meanwhile: nobody knows how long GitHub stays away.
    async fn pause(&self, run: &Run, why: &str) -> Result<(), Ending> {
        self.show(run.number, Some(why.to_owned()));
        let coming = run.coming();
        let comes = coming.is_some();
        drop(coming);
        let waited = self.wait(run, self.config.interval).await;
        if comes {
            *run.coming.lock().expect("lock poisoned") = Some(self.machine.expect());
        }
        self.show(run.number, None);
        waited
    }

    /// `Err` when the owner's Stop comes first.
    async fn wait(&self, run: &Run, time: Duration) -> Result<(), Ending> {
        let mut kill = run.kill.clone();
        tokio::select! {
            () = tokio::time::sleep(time) => Ok(()),
            () = kill.requested() => Err(Ending::Killed),
        }
    }

    /// Shows what the issue does right now.
    fn show(&self, issue: u64, now: Option<String>) {
        // Nobody listens once the project closes.
        let _ = self.nows.send((issue, now));
    }

    // --- The run log ---

    /// The step's row and its attempt: the one it has, else a new one.
    async fn row(
        &self,
        run: &Run,
        step: Step,
        row: Option<(i64, u32)>,
    ) -> Result<(i64, u32), Ending> {
        match row {
            Some(row) => Ok(row),
            None => self.open_row(run, step).await,
        }
    }

    /// Records a step as it starts and returns its row and its attempt, which counts on from
    /// the issue's earlier runs. `Err` ends the issue when the run log fails.
    async fn open_row(&self, run: &Run, step: Step) -> Result<(i64, u32), Ending> {
        let mut new = NewStep {
            issue: run.number,
            step,
            attempt: 1,
            session_id: None,
            worktree: Some(run.worktree.clone()),
            branch: Some(run.branch.clone()),
            started_at: now_unix(),
        };
        let opened = with_store(&self.store, move |store| {
            new.attempt = store.next_attempt(new.issue, step)?;
            Ok((store.start_step(&new)?, new.attempt))
        });
        opened.await.map_err(log_failed)
    }

    /// The owner's messages to the issue that no session got yet.
    async fn take_messages(&self, issue: u64, row: i64) -> Vec<String> {
        with_store(&self.store, move |store| store.take_messages(issue, row))
            .await
            .unwrap_or_else(|error| {
                tracing::error!(issue, "cannot read the owner's messages: {error:#}");
                Vec::new()
            })
    }

    /// What the owner told the session of step `row` without a sign that it read it, for the
    /// end of its next prompt.
    async fn told_again(&self, row: i64) -> String {
        let told = with_store(&self.store, move |store| store.take_told(row)).await;
        with_intro(&told.unwrap_or_else(|error| {
            tracing::error!("cannot read the owner's messages: {error:#}");
            Vec::new()
        }))
    }

    async fn record_session(&self, row: i64, session_id: &str) {
        let session_id = session_id.to_owned();
        self.log(move |store| store.set_session_id(row, &session_id))
            .await;
    }

    pub(super) async fn end_row(&self, row: i64, outcome: Outcome) {
        self.log(move |store| store.end_step(row, now_unix(), outcome))
            .await;
    }

    /// Notes something in the run log. The issue goes on without it.
    pub(super) async fn log(
        &self,
        work: impl FnOnce(&mut Store) -> anyhow::Result<()> + Send + 'static,
    ) {
        if let Err(error) = with_store(&self.store, work).await {
            tracing::error!("cannot write the run log: {error:#}");
        }
    }
}

/// How the first wait for CI of a run begins: in `row`, with a session when one was at it.
fn first_round(row: Option<(i64, u32)>, start: Start) -> CiRound {
    CiRound {
        row,
        fix: match start {
            // Then the driver waited for CI.
            Start::Fresh(_) => None,
            resume => Some(resume),
        },
        ..CiRound::default()
    }
}

/// Whether a worktree is missing because git could not fetch.
pub(super) fn is_fetch(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("`git fetch")
}

fn unreadable(error: &anyhow::Error) -> Ending {
    Ending::Failed(format!("GitHub cannot be read: {error:#}"))
}

fn log_failed(error: anyhow::Error) -> Ending {
    Ending::Failed(format!("The run log failed: {error:#}"))
}

/// How the run of an issue ends that somebody closed meanwhile, whether by merging its PR or
/// not: there is nothing left to do, and nothing went wrong.
fn closed_meanwhile(run: &Run) -> Ending {
    tracing::info!(issue = run.number, "merged or closed meanwhile");
    Ending::Done
}

/// PR `number`, while it is open.
fn open_in(state: &DriverState, number: u64) -> Option<PullRequest> {
    let pr = state.snapshot.as_ref()?.pr(number)?;
    (pr.state == PrState::Open).then(|| pr.clone())
}

/// The head of the round's branch, which GitHub knows before that of its PR.
fn head_of(state: &DriverState, run: &Run, pr: &PullRequest) -> String {
    let read = state.snapshot.as_ref();
    let branch = read.and_then(|read| read.branches.get(&run.branch));
    branch.map_or_else(|| pr.head_commit.clone(), |branch| branch.head.clone())
}

fn steps_in(state: &DriverState, number: u64) -> &[StepRecord] {
    state.steps.get(&number).map_or(&[], Vec::as_slice)
}

/// When a usage limit that said `resets_at` is worth another try.
fn limit_ends(resets_at: Option<u64>) -> u64 {
    let now = now_unix();
    match resets_at {
        Some(resets_at) if resets_at > now => resets_at,
        // The reset has passed, yet the session is still refused.
        Some(_) => now + LIMIT_AGAIN_SECONDS,
        None => now + LIMIT_RETRY_SECONDS,
    }
}
