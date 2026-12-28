//! What the driver knows, and the rules that change it: [`apply`] for the owner's orders,
//! [`apply_event`] for what the worker reports and [`apply_read`] for a read of GitHub. All
//! pure, so every rule is a unit test.
//!
//! The words: an [`Entry`] is something the owner switched on, a milestone or one issue. A
//! [`Round`] is one branch of a milestone from its creation to the merge of its PR. The round's
//! *own work* is the driver's work on that PR; it goes by the PR's number wherever an issue goes
//! by its own.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use crate::changes::{self, Changed, Commits, Watched};
use crate::github::{CiStatus, Issue, Known, PrState, PullRequest, Snapshot, link_prs};
use crate::model::{ActError, ActErrorKind, Step};
use crate::picker::{self, IDEA, LastSteps, NEEDS_DESIGN};
use crate::store::{StepRecord, gate_passed};
use crate::{landing, transcript, worktree};

/// Failures in a row that pause the project.
pub const MAX_FAILURES_IN_A_ROW: u32 = 2;

/// How old a round's branch has to be before its absence means that somebody deleted it.
const NEW_BRANCH_SECONDS: u64 = 5 * 60;

/// Why the project paused by itself.
pub const PAUSED_AFTER_FAILURES: &str = "Two failures in a row";
/// The reason of an issue the owner stopped.
pub const STOPPED_BY_OWNER: &str = "Stopped by you";
/// The reason of an issue whose session asked something.
pub const STOPPED_WITH_QUESTION: &str = "Its session has a question";
/// A step failed and afterhours ended before it could say why.
pub const FAILED_BEFORE_RESTART: &str = "A step failed right before afterhours ended";

/// Something the owner switched on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Entry {
    /// A milestone, by its title.
    Milestone(String),
    /// One issue by itself. Its PR merges into the default branch.
    Issue(u64),
}

impl Entry {
    /// The same after milestones got new titles, by their old ones.
    pub fn renamed(&self, titles: &BTreeMap<String, String>) -> Self {
        match self {
            Self::Milestone(title) => Self::Milestone(titles.get(title).unwrap_or(title).clone()),
            Self::Issue(number) => Self::Issue(*number),
        }
    }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Milestone(title) => f.write_str(title),
            Self::Issue(number) => write!(f, "#{number}"),
        }
    }
}

impl From<&str> for Entry {
    /// The text form in the run log: a milestone's title, or `#123`.
    fn from(text: &str) -> Self {
        let number = text.strip_prefix('#').and_then(|rest| rest.parse().ok());
        number.map_or_else(|| Self::Milestone(text.to_owned()), Self::Issue)
    }
}

/// An entry and whether it is on. One that is off is kept while something of it is left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    pub entry: Entry,
    pub on: bool,
}

/// One branch of a milestone, from its creation to the merge of its PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round {
    /// The milestone's title.
    pub milestone: String,
    /// It names the round: no two rounds ever have the same.
    pub branch: String,
    /// Its PR into the default branch, once there is one.
    pub pr: Option<u64>,
    /// The head of the branch that the round's own work is through with: with it the PR is
    /// ready, unless it is still a draft because issues of the milestone are missing.
    pub finished_head: Option<String>,
    /// The owner asked for changes, or answered: the own work begins again.
    pub changes_asked: bool,
    /// With `changes_asked`: the owner only let it go on and wrote nothing. After a failed gate or
    /// CI step only that step runs again, see [`crate::picker::own_work_due`].
    pub without_words: bool,
    /// The driver only brought the finished branch up to date: CI has to pass again, but no
    /// session is needed.
    pub updated: bool,
    /// The owner takes it as it is, whatever is missing: its PR gets ready all the same.
    pub accepted: bool,
    /// Unix seconds, like the other times.
    pub created_at: u64,
    pub merged_at: Option<u64>,
    /// The owner threw it away.
    pub discarded_at: Option<u64>,
    /// It is over, and what it left on GitHub is gone.
    pub tidied: bool,
}

impl Round {
    pub fn new(milestone: &str, branch: &str, at: u64) -> Self {
        Self {
            milestone: milestone.to_owned(),
            branch: branch.to_owned(),
            pr: None,
            finished_head: None,
            changes_asked: false,
            without_words: false,
            updated: false,
            accepted: false,
            created_at: at,
            merged_at: None,
            discarded_at: None,
            tidied: false,
        }
    }

    pub fn is_open(&self) -> bool {
        self.merged_at.is_none() && self.discarded_at.is_none()
    }

    /// The round's PR as GitHub has it, open or merged.
    pub fn pr_in<'a>(&self, snapshot: &'a Snapshot) -> Option<&'a PullRequest> {
        if let Some(number) = self.pr {
            return snapshot.pr(number);
        }
        // Opened, but the run log does not know it: afterhours ended in between, or the owner
        // opened it.
        let default = &snapshot.repo.default_branch;
        let mut prs = snapshot.prs.iter().rev();
        prs.find(|pr| !pr.from_fork && pr.head_branch == self.branch && pr.base_branch == *default)
    }

    /// Whether its PR waits for the owner's merge: the own work is through with this head, or
    /// CI passed on one the driver only brought up to date. `past_gate`: so did the project's gate,
    /// when it has one. See [`DriverState::is_ready`].
    fn is_ready(&self, snapshot: &Snapshot, past_gate: bool) -> bool {
        let Some(pr) = self.pr_in(snapshot) else {
            return false;
        };
        let finished = self.finished_head.as_ref() == Some(&pr.head_commit);
        let updated = self.updated && pr.ci == CiStatus::Success && past_gate;
        self.is_open()
            && !self.changes_asked
            && !pr.draft
            && pr.state == PrState::Open
            && (finished || updated)
    }

    /// The round's own work as an issue, numbered by its PR, so steps, sessions and messages
    /// work for it like for any other.
    pub fn own_work(&self, snapshot: &Snapshot) -> Option<Issue> {
        let pr = self.pr_in(snapshot)?;
        Some(Issue {
            number: pr.number,
            title: self.milestone.clone(),
            url: pr.url.clone(),
            body: String::new(),
            open: pr.state == PrState::Open,
            milestone: Some(self.milestone.clone()),
            author: pr.author.clone(),
            assignees: Vec::new(),
            labels: pr.labels.clone(),
            comment_authors: pr.comment_authors.clone(),
            comment_count: u32::try_from(pr.comment_authors.len()).unwrap_or(u32::MAX),
            blocked_by: Vec::new(),
            blocked_elsewhere: Vec::new(),
            blocking: Vec::new(),
            pull_requests: vec![pr.clone()],
            target: snapshot.repo.default_branch.clone(),
            landed: false,
        })
    }
}

/// Whether the project's driver takes issues.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunState {
    /// Nothing is switched on.
    #[default]
    Idle,
    Running,
    /// Paused, but what runs finishes first.
    Pausing,
    Paused,
}

/// Something about an issue that the owner has to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The issue, or the PR of a round's own work.
    pub issue: u64,
    /// Its title: GitHub may no longer list it.
    pub title: String,
    pub kind: ItemKind,
    /// One short sentence without a full stop.
    pub reason: String,
    /// What its session asked, when the driver could read it.
    pub question: Option<String>,
    /// Unix seconds.
    pub since: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    /// Its session stopped with a question.
    Question,
    Failed,
    /// Only the owner can let it land.
    Look,
    /// The owner stopped it. They know, so it does not wait for them.
    Stopped,
    /// The project paused by itself, at this issue's failure.
    Paused,
    /// The worktree of an issue that is over holds work that is nowhere else, or git did not
    /// remove it.
    WorktreeKept,
    /// The owner took such a worktree off their list. Nothing to show.
    WorktreeSeen,
    /// A PR, which the item goes by, landed in the default branch instead of its milestone's:
    /// somebody pointed it there at the same moment.
    Astray,
}

/// Which kinds of PR the repository runs no checks on, as far as the driver waited to see.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoChecks {
    /// PRs into a round's branch.
    pub round: bool,
    /// PRs into the default branch.
    pub default: bool,
}

/// The owner's word that a PR lands although a comment or a review thread is open. It holds for
/// what they saw, not for what somebody writes after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Approval {
    pub head: String,
    pub said: Said,
}

/// How much others said about an issue and its PR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Said {
    /// Comments and reviews that are not the owner's.
    pub others: u32,
    /// Review threads that nobody resolved, whoever began them.
    pub threads: u32,
}

/// The part of the state that the run log keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Kept {
    pub run_state: RunState,
    /// Issues in a row that failed.
    pub failures: u32,
    /// The one that was switched on first on top.
    pub entries: Vec<Switch>,
    /// Every round there ever was, the oldest first.
    pub rounds: Vec<Round>,
    pub items: Vec<Item>,
    /// The PRs the owner lets land as they saw them.
    pub approved: BTreeMap<u64, Approval>,
    pub no_checks: NoChecks,
    /// The titles of the milestones that entries and rounds go by, by GitHub's number: that one
    /// stays when the owner renames a milestone.
    pub milestones: BTreeMap<u64, String>,
}

impl Kept {
    pub fn is_on(&self, entry: &Entry) -> bool {
        let mut entries = self.entries.iter();
        entries.any(|switch| switch.on && switch.entry == *entry)
    }

    /// The entries that are on, the one that was switched on first on top.
    pub fn on(&self) -> impl Iterator<Item = &Entry> {
        let on = self.entries.iter().filter(|switch| switch.on);
        on.map(|switch| &switch.entry)
    }

    /// The issues that go by themselves: their PRs merge into the default branch, also while
    /// their entry is off.
    pub fn singles(&self) -> BTreeSet<u64> {
        let single = |switch: &Switch| match switch.entry {
            Entry::Issue(number) => Some(number),
            Entry::Milestone(_) => None,
        };
        self.entries.iter().filter_map(single).collect()
    }

    /// What has to be on for the driver to take this issue.
    pub fn entry_of(&self, issue: &Issue) -> Entry {
        entry_of(issue, &self.singles())
    }

    /// The milestone's open round.
    pub fn round(&self, milestone: &str) -> Option<&Round> {
        let mut rounds = self.rounds.iter();
        rounds.find(|round| round.is_open() && round.milestone == milestone)
    }

    /// The open round whose own work goes by this number.
    pub fn round_of_pr(&self, pr: u64) -> Option<&Round> {
        let mut rounds = self.rounds.iter();
        rounds.find(|round| round.is_open() && round.pr == Some(pr))
    }

    fn round_mut(&mut self, branch: &str) -> Option<&mut Round> {
        self.rounds.iter_mut().find(|round| round.branch == branch)
    }

    /// Issue `number`, or the own work with this number.
    pub fn issue_in(&self, snapshot: &Snapshot, number: u64) -> Option<Issue> {
        let issue = snapshot.issue(number).cloned();
        issue.or_else(|| self.round_of_pr(number)?.own_work(snapshot))
    }

    /// The owner's word for this PR with the head it has now. [`crate::landing::gate_for`] says
    /// whether it still holds.
    pub fn word_for(&self, pr: &PullRequest) -> Option<&Approval> {
        let word = self.approved.get(&pr.number);
        word.filter(|word| word.head == pr.head_commit)
    }

    pub fn item(&self, issue: u64, kind: ItemKind) -> Option<&Item> {
        let mut items = self.items.iter();
        items.find(|item| item.issue == issue && item.kind == kind)
    }
}

/// [`Kept::entry_of`], when the issues that go by themselves are at hand.
pub fn entry_of(issue: &Issue, singles: &BTreeSet<u64>) -> Entry {
    match &issue.milestone {
        Some(title) if !singles.contains(&issue.number) => Entry::Milestone(title.clone()),
        _ => Entry::Issue(issue.number),
    }
}

/// An issue the driver works on now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// The issue, or the PR of a round's own work.
    pub issue: u64,
    pub title: String,
    pub entry: Entry,
    /// It is the own work of the entry's round.
    pub own: bool,
    pub step: Step,
    /// When the step started, in Unix seconds.
    pub since: u64,
    /// The name of the step's transcript, once a session runs, or of the setup's output.
    pub transcript: Option<String>,
    /// What it does right now, in a few words.
    pub now: Option<String>,
}

impl Running {
    /// No session of it runs or wants to: only CI is on.
    pub fn waits_for_ci(&self) -> bool {
        self.step == Step::Ci && self.transcript.is_none()
    }

    /// The project's gate command runs or is about to, not a session that fixes what it found.
    pub fn runs_gate(&self) -> bool {
        let log = self.transcript.as_deref().is_some_and(transcript::is_log);
        self.step == Step::Gate && log
    }
}

/// A session that answers the owner without going on, or that is open in a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Talk {
    pub issue: u64,
    /// The name of the transcript it goes on in.
    pub transcript: String,
    /// Unix seconds.
    pub since: u64,
    pub terminal: bool,
}

/// Why the last read of GitHub failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadError {
    pub text: String,
    /// GitHub was away, and the driver goes on by itself once it is back. Else it refused.
    pub offline: bool,
}

/// Whether `error` says that GitHub no longer takes the owner's sign-in, or that `gh` has none.
pub fn is_signed_out(error: &str) -> bool {
    error.contains("answered 401") || error.contains("gh auth")
}

/// Every step in the run log, by issue, the oldest first.
pub type Steps = BTreeMap<u64, Vec<StepRecord>>;

/// Everything the driver knows. Cheap to clone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriverState {
    pub kept: Kept,
    /// The one that started first on top.
    pub running: Vec<Running>,
    /// The issues that ran when afterhours ended and have not gone on yet.
    pub to_resume: Vec<u64>,
    pub talks: Vec<Talk>,
    /// The last good read, each issue with its PRs; `None` before the first.
    pub snapshot: Option<Arc<Snapshot>>,
    /// Set while the newest read failed.
    pub read_error: Option<ReadError>,
    /// Set while the run log cannot be written.
    pub log_error: Option<String>,
    /// Why GitHub does not take what a milestone needs to go on, by its title.
    pub stuck: BTreeMap<String, String>,
    pub steps: Arc<Steps>,
    /// The project has a gate command.
    pub gated: bool,
    /// What the commits of the rounds changed, as far as the run log knows. It learns of new ones
    /// when the driver writes a round's PR.
    pub commits: Arc<Commits>,
    /// The tests and checks the owner wants to hear of.
    pub watched: Watched,
}

impl DriverState {
    /// Whether the PR of `round` waits for the owner's merge, as far as the last read says.
    pub fn is_ready(&self, round: &Round) -> bool {
        self.snapshot.as_ref().is_some_and(|read| {
            let past = |pr: &PullRequest| self.is_past_gate(pr.number, &pr.head_commit);
            round.is_ready(read, round.pr_in(read).is_some_and(past))
        })
    }

    /// Whether nothing is left for the gate on commit `head` of the round's PR `pr`: it passed
    /// there, or the project has none.
    pub fn is_past_gate(&self, pr: u64, head: &str) -> bool {
        let steps = self.steps.get(&pr).map_or(&[][..], Vec::as_slice);
        !self.gated || gate_passed(steps, head) == Some(true)
    }

    /// The tests and checks that what is in the round on `branch` changed.
    pub fn changed_checks(&self, branch: &str) -> Vec<Changed> {
        let (Some(read), Some(commits)) = (&self.snapshot, self.commits.get(branch)) else {
            return Vec::new();
        };
        let landed = landing::landings(read, branch);
        changes::changed(&read.repo.name, commits, &landed, &self.watched)
    }

    pub fn runs(&self, issue: u64) -> bool {
        self.running.iter().any(|running| running.issue == issue)
    }

    /// Whether the PC has to stay awake: an issue runs, or a session answers the owner. With a
    /// terminal they sit in front of it.
    pub fn works(&self) -> bool {
        !self.running.is_empty() || self.talks.iter().any(|talk| !talk.terminal)
    }

    /// Whether an issue's run waits for CI now, so GitHub is worth a look more often.
    pub fn waits_for_ci(&self) -> bool {
        self.running.iter().any(Running::waits_for_ci)
    }

    pub fn talk(&self, issue: u64) -> Option<&Talk> {
        self.talks.iter().find(|talk| talk.issue == issue)
    }

    /// Issue `number`, or the own work with this number, as the last read had it.
    pub fn issue(&self, number: u64) -> Option<Issue> {
        self.kept.issue_in(self.snapshot.as_ref()?, number)
    }

    /// What the issue, or the own work with this number, is taken for, and whether it is own
    /// work.
    pub fn entry_of(&self, number: u64) -> (Entry, bool) {
        if let Some(round) = self.kept.round_of_pr(number) {
            return (Entry::Milestone(round.milestone.clone()), true);
        }
        let issue = self.issue(number);
        let entry = issue.map(|issue| self.kept.entry_of(&issue));
        (entry.unwrap_or(Entry::Issue(number)), false)
    }

    /// The newest step of the issue that still counts.
    pub fn last_step(&self, number: u64) -> Option<&StepRecord> {
        let last = self.steps.get(&number)?.last()?;
        let issue = self.snapshot.as_ref().and_then(|read| read.issue(number));
        issue
            .is_none_or(|issue| !is_forgotten(last, issue, &self.kept))
            .then_some(last)
    }
}

/// Whether the owner threw away the round this step worked for: the issue starts from nothing
/// again.
pub fn is_forgotten(step: &StepRecord, issue: &Issue, kept: &Kept) -> bool {
    let Entry::Milestone(title) = kept.entry_of(issue) else {
        return false;
    };
    let mut rounds = kept.rounds.iter();
    rounds.any(|round| {
        round.milestone == title && round.discarded_at.is_some_and(|at| step.started_at <= at)
    })
}

/// The newest step of each issue that still counts.
pub fn last_steps(state: &DriverState) -> LastSteps {
    let numbers = state.steps.keys();
    numbers
        .filter_map(|number| Some((*number, state.last_step(*number)?.clone())))
        .collect()
}

/// An order of the owner, once GitHub took what it needs of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Order {
    /// Switch an entry on, with the round that was made for it.
    SwitchOn {
        entry: Entry,
        round: Option<Round>,
    },
    /// Switch it off. What runs finishes.
    SwitchOff {
        entry: Entry,
    },
    /// Start nothing new. What runs finishes.
    Pause,
    Resume,
    /// End the issue's session now, or the one that answers the owner. An issue switched on by
    /// itself that has yet to start goes off.
    Stop {
        issue: u64,
    },
    /// The owner dealt with an item; `None` for the project's own.
    Dismiss {
        issue: Option<u64>,
        kind: ItemKind,
    },
    /// The owner let the issue go on: what it needed them for is settled.
    GivenBack {
        issue: u64,
        on: Option<Entry>,
        /// Words of theirs wait for its next session.
        words: bool,
    },
    /// The owner lets this PR land as it is.
    Approve {
        issue: u64,
        pr: u64,
        word: Approval,
    },
    /// The owner takes the round with this PR as it is, though issues are missing.
    Accept {
        pr: u64,
    },
    /// The round's PR merged.
    Merged {
        branch: String,
    },
    /// The round's branch was brought up to date for the merge.
    Updated {
        branch: String,
    },
    /// The owner threw the round away.
    Discard {
        branch: String,
    },
    /// A session answers the owner, or shows in a terminal.
    Talk(Talk),
    TalkEnded {
        issue: u64,
    },
}

/// An [`ActError`] that says why the order does not fit how things are now.
pub fn rejected<T>(text: impl Into<String>) -> Result<T, ActError> {
    Err(ActError {
        kind: ActErrorKind::Rejected,
        text: text.into(),
    })
}

/// Applies one order at `now` (Unix seconds). When it is rejected, the state stays as it was.
pub fn apply(state: &mut DriverState, order: Order, now: u64) -> Result<(), ActError> {
    match order {
        Order::SwitchOn { entry, round } => {
            if let Some(round) = &round {
                // What was wrong with the branch before is over.
                state.stuck.remove(&round.milestone);
            }
            state.kept.rounds.extend(round);
            switch_on(&mut state.kept, entry);
            resume(state);
            Ok(())
        }
        Order::SwitchOff { entry } => {
            if !state.kept.is_on(&entry) {
                return rejected(format!("{entry} is not on."));
            }
            switch_off(&mut state.kept, &entry);
            rest(state);
            Ok(())
        }
        Order::Pause => match state.kept.run_state {
            RunState::Running => {
                state.kept.run_state = RunState::Pausing;
                rest(state);
                Ok(())
            }
            RunState::Pausing | RunState::Paused => rejected("It is paused already."),
            RunState::Idle => rejected("Nothing is on."),
        },
        Order::Resume => {
            if state.kept.run_state == RunState::Idle {
                return rejected("Nothing is on: run a milestone or an issue.");
            }
            resume(state);
            rest(state);
            Ok(())
        }
        Order::Stop { issue } => {
            match state.talk(issue) {
                Some(talk) if talk.terminal => return rejected(in_terminal(issue)),
                // Its own task takes it off the state once the session has ended.
                Some(_) => return Ok(()),
                None => {}
            }
            let Some(index) = state.running.iter().position(|on| on.issue == issue) else {
                return take_back(state, issue);
            };
            let running = state.running.remove(index);
            flag(
                &mut state.kept,
                stopped(running.issue, running.title.clone(), now),
            );
            rest(state);
            Ok(())
        }
        Order::Dismiss { issue, kind } => dismiss(state, issue, kind),
        Order::GivenBack { issue, on, words } => {
            settle(&mut state.kept, issue);
            if let Some(round) = open_round_of_pr(&mut state.kept, issue) {
                round.changes_asked = true;
                round.without_words = !words;
            }
            if let Some(entry) = on {
                go_on(&mut state.kept, entry);
            }
            Ok(())
        }
        Order::Approve { issue, pr, word } => {
            state.kept.approved.insert(pr, word);
            unflag(&mut state.kept, issue, ItemKind::Look);
            Ok(())
        }
        Order::Accept { pr } => {
            let Some(round) = open_round_of_pr(&mut state.kept, pr) else {
                return rejected(format!("#{pr} is no milestone's PR."));
            };
            round.accepted = true;
            let read = state.snapshot.as_ref();
            let branch = read.and_then(|read| read.branches.get(&round.branch));
            if branch.is_some_and(|branch| round.finished_head.as_ref() == Some(&branch.head)) {
                // Only CI has yet to pass, also where GitHub has no drafts and the PR looks
                // ready. What came in since needs the whole own work.
                round.finished_head = None;
                round.updated = true;
            }
            let entry = Entry::Milestone(round.milestone.clone());
            unflag(&mut state.kept, pr, ItemKind::Look);
            go_on(&mut state.kept, entry);
            Ok(())
        }
        Order::Merged { branch } => {
            end_round(&mut state.kept, &branch, |round| {
                round.merged_at = Some(now)
            });
            rest(state);
            Ok(())
        }
        Order::Discard { branch } => {
            let mut rounds = state.kept.rounds.iter();
            if let Some(round) = rounds.find(|round| round.is_open() && round.branch == branch) {
                // What a restart was to go on with is thrown away too.
                let entry = Entry::Milestone(round.milestone.clone());
                let mut left = std::mem::take(&mut state.to_resume);
                left.retain(|number| state.entry_of(*number).0 != entry);
                state.to_resume = left;
            }
            end_round(&mut state.kept, &branch, |round| {
                round.discarded_at = Some(now);
            });
            // Its issues begin anew: nothing of what their sessions left is open.
            let round = state.kept.rounds.iter().find(|on| on.branch == branch);
            if let (Some(round), Some(snapshot)) = (round, &state.snapshot) {
                let title = round.milestone.clone();
                for issue in &snapshot.issues {
                    if state.kept.entry_of(issue) == Entry::Milestone(title.clone()) {
                        settle(&mut state.kept, issue.number);
                    }
                }
            }
            rest(state);
            Ok(())
        }
        Order::Updated { branch } => {
            let mut entry = None;
            if let Some(round) = state.kept.round_mut(&branch) {
                round.updated = true;
                entry = Some(Entry::Milestone(round.milestone.clone()));
            }
            // Its own work has to run the gate there, before the owner can merge it.
            if let Some(entry) = entry.filter(|_| state.gated) {
                go_on(&mut state.kept, entry);
            }
            Ok(())
        }
        Order::Talk(talk) => {
            state.talks.retain(|other| other.issue != talk.issue);
            state.talks.push(talk);
            Ok(())
        }
        Order::TalkEnded { issue } => {
            state.talks.retain(|talk| talk.issue != issue);
            Ok(())
        }
    }
}

/// Switches an issue off that was switched on by itself and does not run yet.
fn take_back(state: &mut DriverState, issue: u64) -> Result<(), ActError> {
    let entry = Entry::Issue(issue);
    if !state.kept.is_on(&entry) || state.to_resume.contains(&issue) {
        return rejected(format!("#{issue} no longer runs."));
    }
    match state.last_step(issue) {
        // Its branch began at the default one: it stays an issue by itself.
        Some(_) => switch_off(&mut state.kept, &entry),
        None => state.kept.entries.retain(|switch| switch.entry != entry),
    }
    rest(state);
    Ok(())
}

/// The driver takes issues again, whatever paused it.
fn resume(state: &mut DriverState) {
    let kept = &mut state.kept;
    kept.items.retain(|item| item.kind != ItemKind::Paused);
    kept.run_state = RunState::Running;
}

/// One that was off goes to the end: the one switched on first is taken first.
fn switch_on(kept: &mut Kept, entry: Entry) {
    if kept.is_on(&entry) {
        return;
    }
    kept.entries.retain(|switch| switch.entry != entry);
    kept.entries.push(Switch { entry, on: true });
}

/// The owner lets something of the entry go on. What they paused stays paused.
fn go_on(kept: &mut Kept, entry: Entry) {
    switch_on(kept, entry);
    if kept.run_state == RunState::Idle {
        kept.run_state = RunState::Running;
    }
}

fn switch_off(kept: &mut Kept, entry: &Entry) {
    for switch in &mut kept.entries {
        if switch.entry == *entry {
            switch.on = false;
        }
    }
}

/// A pause comes into effect, and a project with nothing on rests, once nothing runs any more
/// and nothing that ran before a restart has to go on.
pub fn rest(state: &mut DriverState) {
    if !state.running.is_empty() || !state.to_resume.is_empty() {
        return;
    }
    let kept = &mut state.kept;
    match kept.run_state {
        RunState::Pausing => kept.run_state = RunState::Paused,
        RunState::Running if kept.on().next().is_none() => kept.run_state = RunState::Idle,
        _ => {}
    }
}

/// The round is over: `how` says so in it. Its milestone goes off, and nothing of its own work
/// waits for the owner any more.
fn end_round(kept: &mut Kept, branch: &str, how: impl FnOnce(&mut Round)) {
    let Some(round) = kept.round_mut(branch).filter(|round| round.is_open()) else {
        return;
    };
    how(round);
    let (milestone, pr) = (round.milestone.clone(), round.pr);
    if let Some(pr) = pr {
        settle(kept, pr);
    }
    switch_off(kept, &Entry::Milestone(milestone));
}

fn open_round_of_pr(kept: &mut Kept, pr: u64) -> Option<&mut Round> {
    let mut rounds = kept.rounds.iter_mut();
    rounds.find(|round| round.is_open() && round.pr == Some(pr))
}

fn dismiss(state: &mut DriverState, issue: Option<u64>, kind: ItemKind) -> Result<(), ActError> {
    match kind {
        ItemKind::Look => {
            return rejected("It goes once you let it go on or take it as it is.");
        }
        // The driver looks at the worktrees again and again, and would list it anew.
        ItemKind::WorktreeKept => {
            let mut items = state.kept.items.iter_mut();
            let Some(item) = items.find(|item| item.kind == kind && Some(item.issue) == issue)
            else {
                return rejected("It is settled already.");
            };
            item.kind = ItemKind::WorktreeSeen;
            return Ok(());
        }
        _ => {}
    }
    let before = state.kept.items.len();
    let items = &mut state.kept.items;
    items.retain(|item| item.kind != kind || issue.is_some_and(|issue| item.issue != issue));
    if items.len() == before {
        return rejected("It is settled already.");
    }
    Ok(())
}

pub fn in_terminal(issue: u64) -> String {
    format!("The session of #{issue} is open in a terminal: close that window first.")
}

fn stopped(issue: u64, title: String, since: u64) -> Item {
    Item {
        issue,
        title,
        kind: ItemKind::Stopped,
        reason: STOPPED_BY_OWNER.to_owned(),
        question: None,
        since,
    }
}

/// Takes what the issue needed the owner for off the list: it runs again, or it is back with
/// the driver. A kept worktree still needs them. So does the pause that two failures caused: it
/// has the number of the second one, but it is the project's, and only a resume ends it.
fn settle(kept: &mut Kept, issue: u64) {
    use ItemKind::{Paused, WorktreeKept, WorktreeSeen};
    let stays = |kind| matches!(kind, Paused | WorktreeKept | WorktreeSeen);
    kept.items
        .retain(|item| item.issue != issue || stays(item.kind));
}

fn unflag(kept: &mut Kept, issue: u64, kind: ItemKind) {
    kept.items
        .retain(|item| item.issue != issue || item.kind != kind);
}

/// Lists an item. An issue has one of each kind, the newest; one that says the same again has
/// waited since the first time.
fn flag(kept: &mut Kept, mut item: Item) {
    let same = |listed: &&mut Item| listed.issue == item.issue && listed.kind == item.kind;
    match kept.items.iter_mut().find(same) {
        Some(listed) => {
            if listed.reason == item.reason && listed.question == item.question {
                item.since = listed.since;
            }
            *listed = item;
        }
        None => kept.items.push(item),
    }
}

/// What the worker reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The worker takes an issue. `running` shows how its run begins.
    Started {
        running: Running,
        /// It ran when afterhours ended. A pause lets it finish too.
        resumed: bool,
        /// The owner asked for this very thing, so its entry may be off.
        asked: bool,
    },
    /// A step of a running issue started.
    Step {
        issue: u64,
        step: Step,
        /// Unix seconds.
        at: u64,
        /// The name of the step's transcript, when a session runs.
        transcript: Option<String>,
        now: Option<String>,
    },
    /// The issue's run is over, one way or the other.
    Ended {
        issue: u64,
        title: String,
        ending: Ending,
    },
    /// An issue that a restart was to go on with is over.
    Over { issue: u64 },
    /// Only the owner can let the issue land.
    Look {
        issue: u64,
        title: String,
        reason: String,
    },
    /// That is settled: the comment or the thread is gone.
    Fine { issue: u64 },
    /// GitHub refused to land it, outside its own run.
    LandingRefused {
        issue: u64,
        title: String,
        reason: String,
    },
    /// The driver kept a merged PR's worktree, for `reason`.
    WorktreeKept {
        issue: u64,
        title: String,
        reason: String,
    },
    /// A merged PR's worktree is gone, whoever removed it.
    WorktreeGone { issue: u64 },
    /// The driver brought PR `pr` up to date, whose head `from` the owner lets land: that holds
    /// for `to` now.
    Carried { pr: u64, from: String, to: String },
    /// An issue's PR merged into this round's branch.
    Landed { branch: String },
    /// It merged into the default branch instead, without the owner's click.
    Astray { pr: u64, into: String },
    /// The round has this PR.
    RoundPr { branch: String, pr: u64 },
    /// The round's own work is through with `head`: CI passed on it, or the PR stays a draft
    /// because issues are missing.
    Finished { branch: String, head: String },
    /// The round's own work ended while the driver can still start issues of the milestone: it
    /// comes again after them, also when nothing lands.
    Unfinished { branch: String },
    /// What the round left on GitHub is gone.
    Tidied { branch: String },
    /// The repository runs no checks on PRs into a round's branch, or into the default one.
    NoChecks { round: bool },
    /// GitHub does not take what this milestone needs to go on, or does again.
    Stuck {
        milestone: String,
        reason: Option<String>,
    },
}

/// Writes what an issue does into the log. Its end and its merge are logged where they happen.
pub fn log_event(event: &Event) {
    match event {
        Event::Started {
            running, resumed, ..
        } => {
            let (issue, step) = (running.issue, transcript::step_name(running.step));
            tracing::info!(issue, step, resumed, "takes the issue");
        }
        Event::Step { issue, step, .. } => {
            let step = transcript::step_name(*step);
            tracing::info!(issue, step, "the step begins");
        }
        Event::Finished { branch, head } => {
            tracing::info!(%branch, %head, "the round's own work is through")
        }
        _ => {}
    }
}

/// How an issue's run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// It landed, or its PR is ready for the owner, or it closed meanwhile.
    Done,
    /// It is through, but only the owner can let it land, or take the round as it is, for this
    /// reason.
    Look(String),
    /// Its session stopped with a question, whose text the driver may have read. Not a
    /// failure.
    Stopped(Option<String>),
    /// Anything else; the reason is for the owner.
    Failed(String),
    /// The owner's Stop ended it.
    Killed,
}

/// Applies one event at `now` (Unix seconds).
///
/// [`Kept::failures`] counts the issues in a row that failed: one that is through resets it, a
/// question leaves it, and [`MAX_FAILURES_IN_A_ROW`] pause the project and start the count
/// again.
pub fn apply_event(state: &mut DriverState, event: Event, now: u64) {
    let kept = &mut state.kept;
    match event {
        Event::Started {
            running,
            resumed,
            asked,
        } => {
            // The owner may have paused, or switched its entry off, while the worker read
            // GitHub. One that ran before a restart goes on all the same.
            let accepted = match kept.run_state {
                RunState::Running => resumed || asked || kept.is_on(&running.entry),
                RunState::Idle => asked,
                RunState::Pausing => resumed,
                RunState::Paused => false,
            };
            if !accepted || state.running.iter().any(|on| on.issue == running.issue) {
                return;
            }
            settle(kept, running.issue);
            if running.own
                && let Some(round) = open_round_of_pr(kept, running.issue)
            {
                // The run log goes on with this run from here on.
                round.changes_asked = false;
                round.without_words = false;
            }
            state.to_resume.retain(|issue| *issue != running.issue);
            state.running.push(running);
        }
        Event::Step {
            issue,
            step,
            at,
            transcript,
            now,
        } => {
            // After a Stop the worker may still report a step it is about to give up.
            if let Some(running) = state.running.iter_mut().find(|on| on.issue == issue) {
                running.step = step;
                running.since = at;
                running.transcript = transcript;
                running.now = now;
            }
        }
        Event::Over { issue } => {
            state.to_resume.retain(|other| *other != issue);
            rest(state);
        }
        Event::Ended {
            issue,
            title,
            ending,
        } => {
            state.running.retain(|on| on.issue != issue);
            state.to_resume.retain(|other| *other != issue);
            ended(kept, issue, title, ending, now);
            rest(state);
        }
        Event::Look {
            issue,
            title,
            reason,
        } => flag(kept, look(issue, title, reason, now)),
        Event::Fine { issue } => unflag(kept, issue, ItemKind::Look),
        Event::LandingRefused {
            issue,
            title,
            reason,
        } => flag(kept, failed(issue, title, reason, now)),
        Event::WorktreeKept {
            issue,
            title,
            reason,
        } => {
            if kept.item(issue, ItemKind::WorktreeSeen).is_none() {
                let item = Item {
                    issue,
                    title,
                    kind: ItemKind::WorktreeKept,
                    reason,
                    question: None,
                    since: now,
                };
                flag(kept, item);
            }
        }
        Event::WorktreeGone { issue } => {
            unflag(kept, issue, ItemKind::WorktreeKept);
            unflag(kept, issue, ItemKind::WorktreeSeen);
        }
        Event::Landed { branch } => {
            // With new work in it, passing CI is not enough.
            if let Some(round) = kept.round_mut(&branch) {
                round.updated = false;
            }
        }
        Event::Carried { pr, from, to } => {
            if let Some(word) = kept.approved.get_mut(&pr).filter(|word| word.head == from) {
                word.head = to;
            }
        }
        Event::Astray { pr, into } => {
            let item = Item {
                issue: pr,
                title: format!("PR #{pr}"),
                kind: ItemKind::Astray,
                reason: format!(
                    "Went into {into} without your click: somebody pointed it there while it \
                     landed. Check it on GitHub"
                ),
                question: None,
                since: now,
            };
            flag(kept, item);
        }
        Event::RoundPr { branch, pr } => {
            if let Some(round) = kept.round_mut(&branch) {
                round.pr = Some(pr);
            }
        }
        Event::Finished { branch, head } => {
            if let Some(round) = kept.round_mut(&branch) {
                round.finished_head = Some(head);
                round.updated = false;
            }
        }
        Event::Unfinished { branch } => {
            if let Some(round) = kept.round_mut(&branch) {
                round.finished_head = None;
            }
        }
        Event::Tidied { branch } => {
            if let Some(round) = kept.round_mut(&branch) {
                round.tidied = true;
            }
        }
        Event::NoChecks { round: true } => kept.no_checks.round = true,
        Event::NoChecks { round: false } => kept.no_checks.default = true,
        Event::Stuck { milestone, reason } => {
            match reason {
                Some(reason) => state.stuck.insert(milestone, reason),
                None => state.stuck.remove(&milestone),
            };
        }
    }
}

fn look(issue: u64, title: String, reason: String, since: u64) -> Item {
    Item {
        issue,
        title,
        kind: ItemKind::Look,
        reason,
        question: None,
        since,
    }
}

fn failed(issue: u64, title: String, reason: String, since: u64) -> Item {
    Item {
        issue,
        title,
        kind: ItemKind::Failed,
        reason,
        question: None,
        since,
    }
}

fn ended(kept: &mut Kept, issue: u64, title: String, ending: Ending, now: u64) {
    match ending {
        Ending::Done => {
            kept.failures = 0;
            settle(kept, issue);
        }
        Ending::Look(reason) => {
            kept.failures = 0;
            settle(kept, issue);
            flag(kept, look(issue, title, reason, now));
        }
        Ending::Stopped(question) => flag(
            kept,
            Item {
                issue,
                title,
                kind: ItemKind::Question,
                reason: STOPPED_WITH_QUESTION.to_owned(),
                question,
                since: now,
            },
        ),
        Ending::Killed => flag(kept, stopped(issue, title, now)),
        Ending::Failed(reason) => {
            flag(kept, failed(issue, title.clone(), reason, now));
            // The pause two failures caused is still on: the others only run out.
            if kept.items.iter().any(|item| item.kind == ItemKind::Paused) {
                return;
            }
            kept.failures += 1;
            if kept.failures < MAX_FAILURES_IN_A_ROW {
                return;
            }
            kept.failures = 0;
            if matches!(kept.run_state, RunState::Running | RunState::Pausing) {
                // Issues that still run finish first.
                kept.run_state = RunState::Pausing;
                kept.items.push(Item {
                    issue,
                    title,
                    kind: ItemKind::Paused,
                    reason: PAUSED_AFTER_FAILURES.to_owned(),
                    question: None,
                    since: now,
                });
            }
        }
    }
}

/// One read of GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub result: Result<Found, ReadError>,
    /// The driver's changes to GitHub that the read can have seen.
    pub epoch: u64,
}

/// What a good read found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// As GitHub has it: no issue has its PRs yet.
    pub snapshot: Snapshot,
    /// The branches it was asked for: one that is not in the snapshot does not exist.
    pub asked: BTreeSet<String>,
    pub steps: Arc<Steps>,
    /// Of the branches it was asked for.
    pub commits: Arc<Commits>,
}

/// Takes over a read at `now` (Unix seconds), and settles what GitHub decided meanwhile: a
/// round whose PR merged or was closed, a question whose label is gone, an issue that closed.
pub fn apply_read(state: &mut DriverState, read: Read, now: u64) {
    let mut found = match read.result {
        Ok(found) => found,
        Err(error) => {
            state.read_error = Some(error);
            return;
        }
    };
    // First of all: the rest goes by the titles of now.
    follow_titles(state, &found.snapshot);
    let kept = &mut state.kept;
    for round in kept.rounds.clone().iter().filter(|round| round.is_open()) {
        settle_round(kept, round, &found, state.snapshot.as_deref(), now);
    }
    // After that: an issue's PR merges into its round only while that is open.
    link_prs(&mut found.snapshot, &known(kept, &found.steps));
    let snapshot = &found.snapshot;
    see_checks(kept, snapshot);
    // An issue by itself is over when it closes.
    kept.entries.retain(|switch| match switch.entry {
        Entry::Issue(number) => snapshot.issue(number).is_some(),
        Entry::Milestone(_) => true,
    });
    kept.approved
        .retain(|pr, _| snapshot.pr(*pr).is_some_and(|pr| pr.state == PrState::Open));
    let mut items = std::mem::take(&mut kept.items);
    items.retain(|item| {
        let issue = kept.issue_in(snapshot, item.issue);
        match item.kind {
            ItemKind::Paused
            | ItemKind::WorktreeKept
            | ItemKind::WorktreeSeen
            | ItemKind::Astray => true,
            // The owner answered on GitHub and took the label off.
            ItemKind::Question => issue.is_some_and(|issue| issue.has_label(NEEDS_DESIGN)),
            ItemKind::Failed | ItemKind::Stopped | ItemKind::Look => {
                issue.is_some_and(|issue| !issue.landed)
            }
        }
    });
    kept.items = items;
    state.snapshot = Some(Arc::new(found.snapshot));
    state.steps = found.steps;
    state.commits = found.commits;
    state.read_error = None;
    rest(state);
}

/// The milestones whose title is not the one `before` had: the new title by the old one.
pub fn renamed(before: &Kept, now: &BTreeMap<u64, String>) -> BTreeMap<String, String> {
    let known = before.milestones.iter();
    let new = known.filter_map(|(number, old)| Some((old, now.get(number)?)));
    new.filter(|(old, new)| old != new)
        .map(|(old, new)| (old.clone(), new.clone()))
        .collect()
}

/// Gives everything that goes by a milestone's title the one it has on GitHub now, and learns
/// the numbers of those it does not know yet.
fn follow_titles(state: &mut DriverState, snapshot: &Snapshot) {
    let titles = snapshot.milestones.iter();
    let titles = titles.map(|milestone| (milestone.number, milestone.title.clone()));
    let titles: BTreeMap<u64, String> = titles.collect();
    let renamed = renamed(&state.kept, &titles);
    let kept = &mut state.kept;
    for (old, new) in &renamed {
        tracing::info!(%old, %new, "the milestone has another title");
    }
    for switch in std::mem::take(&mut kept.entries) {
        let entry = switch.entry.renamed(&renamed);
        // The new title may be on already.
        match kept.entries.iter_mut().find(|known| known.entry == entry) {
            Some(known) => known.on |= switch.on,
            None => kept.entries.push(Switch { entry, ..switch }),
        }
    }
    for round in &mut kept.rounds {
        if let Some(new) = renamed.get(&round.milestone) {
            round.milestone.clone_from(new);
        }
    }
    for running in &mut state.running {
        running.entry = running.entry.renamed(&renamed);
    }
    let stuck = std::mem::take(&mut state.stuck).into_iter();
    let of_now = |title: String| renamed.get(&title).cloned().unwrap_or(title);
    state.stuck = stuck.map(|(on, why)| (of_now(on), why)).collect();
    let mut used: BTreeSet<&str> = kept.rounds.iter().map(|on| on.milestone.as_str()).collect();
    used.extend(
        kept.entries
            .iter()
            .filter_map(|switch| match &switch.entry {
                Entry::Milestone(title) => Some(title.as_str()),
                Entry::Issue(_) => None,
            }),
    );
    kept.milestones.extend(titles);
    kept.milestones
        .retain(|_, title| used.contains(title.as_str()));
}

/// What tells which PR is whose, and where it merges.
fn known(kept: &Kept, steps: &Steps) -> Known {
    let mut branches: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    for step in steps.values().flatten() {
        if let Some(branch) = &step.branch {
            let issues = branches.entry(branch.clone()).or_default();
            issues.insert(step.issue);
        }
    }
    let open = kept.rounds.iter().filter(|round| round.is_open());
    Known {
        branches,
        rounds: open
            .map(|round| (round.milestone.clone(), round.branch.clone()))
            .collect(),
        round_branches: kept.rounds.iter().map(|on| on.branch.clone()).collect(),
        singles: kept.singles(),
    }
}

/// One PR with checks shows that the repository runs them on such PRs after all.
fn see_checks(kept: &mut Kept, snapshot: &Snapshot) {
    let open = snapshot.prs.iter().filter(|pr| pr.state == PrState::Open);
    for pr in open.filter(|pr| pr.ci != CiStatus::None) {
        if pr.base_branch == snapshot.repo.default_branch {
            kept.no_checks.default = false;
        } else if kept.rounds.iter().any(|on| on.branch == pr.base_branch) {
            kept.no_checks.round = false;
        }
    }
}

/// Brings one open round up to what GitHub says. `before` is the read before this one.
fn settle_round(
    kept: &mut Kept,
    round: &Round,
    found: &Found,
    before: Option<&Snapshot>,
    now: u64,
) {
    let (snapshot, asked) = (&found.snapshot, &found.asked);
    let branch = &round.branch;
    let pr = round.pr_in(snapshot);
    // One the driver just opened may take a moment to show.
    let showed = |pr: u64| before.is_none_or(|before| before.pr(pr).is_some());
    // GitHub closes a PR whose branch goes, and may take a moment to show a branch at all.
    let gone = asked.contains(branch)
        && !snapshot.branches.contains_key(branch)
        && pr.is_none_or(|pr| pr.state != PrState::Open)
        && now.saturating_sub(round.created_at) >= NEW_BRANCH_SECONDS;
    match pr {
        Some(pr) if pr.state == PrState::Merged => {
            let at = pr.merged_at.unwrap_or(now);
            let number = pr.number;
            end_round(kept, branch, |round| {
                round.pr = Some(number);
                round.merged_at = Some(at);
            });
        }
        // Somebody deleted the branch, and everything that landed with it.
        _ if gone => end_round(kept, branch, |round| round.discarded_at = Some(now)),
        // The owner opened it, or afterhours ended before it noted its own.
        Some(pr) if round.pr.is_none() => {
            if let Some(round) = kept.round_mut(branch) {
                round.pr = Some(pr.number);
            }
        }
        // The owner closed the PR on GitHub. What landed stays, and Run goes on with a new PR.
        None if round.pr.is_some_and(showed) => {
            settle(kept, round.pr.unwrap_or_default());
            switch_off(kept, &Entry::Milestone(round.milestone.clone()));
            if let Some(round) = kept.round_mut(branch) {
                round.pr = None;
                round.finished_head = None;
                round.changes_asked = false;
                round.without_words = false;
                round.updated = false;
            }
        }
        _ => {}
    }
}

/// Why the driver could do nothing with `issue` if the owner let it go on now.
pub fn cannot_continue(state: &DriverState, issue: u64, owner: &str) -> Option<String> {
    let Some(snapshot) = &state.snapshot else {
        return Some("GitHub has not been read yet: try again in a moment.".to_owned());
    };
    let Some(found) = state.issue(issue) else {
        let mut all = snapshot.issues.iter();
        let of = all.find(|other| {
            let mut prs = other.pull_requests.iter();
            prs.any(|pr| pr.number == issue && pr.state == PrState::Open)
        });
        return Some(match of {
            Some(of) => format!("#{issue} is the PR of #{}: continue that one.", of.number),
            None => format!("#{issue} is not open."),
        });
    };
    if state.kept.round_of_pr(issue).is_some() {
        return None;
    }
    if found.landed {
        return Some(format!(
            "#{issue} has landed: ask for changes on the milestone's PR."
        ));
    }
    let is = |login: &Option<String>| {
        let login = login.as_deref();
        login.is_some_and(|login| login.eq_ignore_ascii_case(owner))
    };
    if !is(&found.author) {
        return Some(format!("#{issue} was written by someone else."));
    }
    let others = found.assignees.iter();
    if let Some(other) = others
        .into_iter()
        .find(|login| !login.eq_ignore_ascii_case(owner))
    {
        return Some(format!("#{issue} is assigned to {other}."));
    }
    if found.has_label(IDEA) {
        return Some(format!("#{issue} is labelled {IDEA}."));
    }
    let known = state.last_step(issue).is_some();
    let decision = found.has_label(NEEDS_DESIGN);
    if !known && !decision && !found.assignees.is_empty() {
        return Some(format!(
            "afterhours never worked on #{issue}, so there is nothing to go on with."
        ));
    }
    None
}

/// The words of a milestone's title that name its branches: `m54-physics`. A title without any
/// goes by the milestone's number.
fn round_slug(title: &str, number: u64) -> String {
    let slug = worktree::slug(title);
    if slug.is_empty() {
        return number.to_string();
    }
    slug
}

/// The names the next round of a milestone can have, the first choice first.
pub fn round_names(title: &str, number: u64, rounds: &[Round]) -> Vec<String> {
    let first = format!("milestone/{}", round_slug(title, number));
    let later = (2..).map(|n| format!("{first}-{n}"));
    std::iter::once(first.clone())
        .chain(later)
        .filter(|name| !rounds.iter().any(|round| round.branch == *name))
        .take(8)
        .collect()
}

/// The first of `names` that nothing on GitHub uses or used, when the snapshot was asked for
/// them.
pub fn free_name(names: Vec<String>, snapshot: &Snapshot) -> Option<String> {
    names.into_iter().find(|name| {
        !snapshot.branches.contains_key(name)
            && !snapshot
                .prs
                .iter()
                .any(|pr| pr.head_branch == *name || pr.base_branch == *name)
    })
}

/// The open PR that somebody else made for this milestone, from a branch with its name, or with
/// its code when the title begins with one: two branches would do the same work.
pub fn taken_elsewhere(title: &str, snapshot: &Snapshot, rounds: &[Round]) -> Option<u64> {
    let number = snapshot.milestone(title).map_or(0, |found| found.number);
    let whole = format!("milestone/{}", round_slug(title, number));
    // The first word of another title says nothing: "Release 1" is not "Release 2".
    let code = picker::code_of(title.trim());
    let start = code.map(|(code, _)| format!("milestone/{}-", code.to_ascii_lowercase()));
    let mut prs = snapshot.prs.iter();
    prs.find(|pr| {
        let head = &pr.head_branch;
        pr.state == PrState::Open
            && (*head == whole || start.as_ref().is_some_and(|start| head.starts_with(start)))
            && !rounds.iter().any(|round| round.branch == *head)
    })
    .map(|pr| pr.number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::Milestone;
    use crate::github::fake::{green_pr, issue, level, snapshot};
    use crate::store::Outcome;

    const OWNER: &str = "owner";
    const ROUND: &str = "milestone/m1";
    /// Long after the rounds here began.
    const NOW: u64 = 10_000;

    fn milestone(title: &str) -> Entry {
        Entry::Milestone(title.to_owned())
    }

    fn switch(entry: Entry, on: bool) -> Switch {
        Switch { entry, on }
    }

    /// M1 is on, with its round open, and the project runs.
    fn running() -> DriverState {
        DriverState {
            kept: Kept {
                run_state: RunState::Running,
                entries: vec![switch(milestone("M1"), true)],
                rounds: vec![Round::new("M1", ROUND, 10)],
                ..Kept::default()
            },
            ..DriverState::default()
        }
    }

    fn run_of(issue: u64) -> Running {
        Running {
            issue,
            title: format!("Issue {issue}"),
            entry: milestone("M1"),
            own: false,
            step: Step::Implement,
            since: 1,
            transcript: None,
            now: None,
        }
    }

    fn start(state: &mut DriverState, running: Running) {
        let event = Event::Started {
            running,
            resumed: false,
            asked: false,
        };
        apply_event(state, event, NOW);
    }

    fn end(state: &mut DriverState, issue: u64, ending: Ending) {
        let event = Event::Ended {
            issue,
            title: format!("Issue {issue}"),
            ending,
        };
        apply_event(state, event, NOW);
    }

    fn fails(state: &mut DriverState, issue: u64) {
        end(state, issue, Ending::Failed("why".to_owned()));
    }

    /// The items, as issue and kind.
    fn items(state: &DriverState) -> Vec<(u64, ItemKind)> {
        let items = state.kept.items.iter();
        items.map(|item| (item.issue, item.kind)).collect()
    }

    fn refused(state: &mut DriverState, order: Order) -> String {
        let before = state.clone();
        let error = apply(state, order, NOW).unwrap_err();
        assert_eq!(*state, before, "a rejected order changes nothing");
        assert_eq!(error.kind, ActErrorKind::Rejected);
        error.text
    }

    fn take(state: &mut DriverState, order: Order) {
        apply(state, order, NOW).unwrap();
    }

    /// A read of GitHub that asked for the round's branch and found it.
    fn read(issues: Vec<Issue>, prs: Vec<PullRequest>) -> Snapshot {
        let mut read = snapshot(issues, prs);
        read.branches.insert(ROUND.to_owned(), level("r0"));
        read
    }

    fn sees(state: &mut DriverState, snapshot: Snapshot) {
        let steps = Arc::clone(&state.steps);
        let commits = Arc::clone(&state.commits);
        let asked = state.kept.rounds.iter().map(|on| on.branch.clone());
        let found = Found {
            snapshot,
            asked: asked.collect(),
            steps,
            commits,
        };
        let read = Read {
            result: Ok(found),
            epoch: 0,
        };
        apply_read(state, read, NOW);
    }

    fn round_pr(change: impl FnOnce(&mut PullRequest)) -> PullRequest {
        let mut pr = PullRequest {
            head_branch: ROUND.to_owned(),
            head_commit: "r0".to_owned(),
            ..green_pr(50)
        };
        change(&mut pr);
        pr
    }

    fn step(id: i64, issue: u64, at: u64) -> StepRecord {
        StepRecord {
            id,
            issue,
            step: Step::Implement,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: Some(format!("issue/{issue}-x")),
            started_at: at,
            ended_at: None,
            outcome: Some(Outcome::Done),
            talked_to: None,
            gate: None,
        }
    }

    // What the owner switches on and off.

    #[test]
    fn what_is_switched_on_runs_in_the_order_it_was_switched_on() {
        let mut state = DriverState::default();
        assert_eq!(state.kept.run_state, RunState::Idle);
        for entry in [milestone("B"), milestone("A"), Entry::Issue(7)] {
            take(&mut state, Order::SwitchOn { entry, round: None });
        }
        assert_eq!(state.kept.run_state, RunState::Running);
        let on = |state: &DriverState| -> Vec<String> {
            state.kept.on().map(ToString::to_string).collect()
        };
        assert_eq!(on(&state), ["B", "A", "#7"]);
        let off = Order::SwitchOff {
            entry: milestone("B"),
        };
        take(&mut state, off);
        assert_eq!(on(&state), ["A", "#7"]);
        let again = Order::SwitchOn {
            entry: milestone("B"),
            round: None,
        };
        take(&mut state, again.clone());
        take(&mut state, again);
        assert_eq!(on(&state), ["A", "#7", "B"], "once, and at the end");
    }

    #[test]
    fn a_project_with_nothing_on_rests_once_nothing_runs() {
        let mut state = running();
        start(&mut state, run_of(1));
        let off = Order::SwitchOff {
            entry: milestone("M1"),
        };
        take(&mut state, off.clone());
        assert_eq!(state.kept.run_state, RunState::Running, "#1 finishes");
        end(&mut state, 1, Ending::Done);
        assert_eq!(state.kept.run_state, RunState::Idle);
        assert_eq!(refused(&mut state, off), "M1 is not on.");
        assert_eq!(refused(&mut state, Order::Pause), "Nothing is on.");
        let text = refused(&mut state, Order::Resume);
        assert!(text.starts_with("Nothing is on"), "{text}");
    }

    #[test]
    fn a_pause_lets_what_runs_finish() {
        let mut state = running();
        start(&mut state, run_of(1));
        take(&mut state, Order::Pause);
        assert_eq!(state.kept.run_state, RunState::Pausing);
        start(&mut state, run_of(2));
        assert!(!state.runs(2), "nothing new starts");
        assert_eq!(refused(&mut state, Order::Pause), "It is paused already.");
        end(&mut state, 1, Ending::Done);
        assert_eq!(state.kept.run_state, RunState::Paused);
        take(&mut state, Order::Resume);
        start(&mut state, run_of(2));
        assert!(state.runs(2));
    }

    #[test]
    fn a_pause_with_nothing_running_is_on_at_once() {
        let mut state = running();
        take(&mut state, Order::Pause);
        assert_eq!(state.kept.run_state, RunState::Paused);
    }

    #[test]
    fn a_pause_waits_for_every_interrupted_issue() {
        let mut state = running();
        state.to_resume = vec![1, 2];
        take(&mut state, Order::Pause);
        let resumed = Event::Started {
            running: run_of(1),
            resumed: true,
            asked: false,
        };
        apply_event(&mut state, resumed, NOW);
        assert!(state.runs(1), "it ran before the pause");
        end(&mut state, 1, Ending::Done);
        assert_eq!(state.kept.run_state, RunState::Pausing);
        apply_event(&mut state, Event::Over { issue: 2 }, NOW);
        assert_eq!(state.kept.run_state, RunState::Paused);
    }

    #[test]
    fn the_state_takes_only_what_is_on_unless_the_owner_asked_for_it() {
        let mut state = running();
        let elsewhere = Running {
            entry: milestone("M2"),
            ..run_of(3)
        };
        start(&mut state, elsewhere.clone());
        assert!(!state.runs(3));
        let asked = Event::Started {
            running: elsewhere,
            resumed: false,
            asked: true,
        };
        apply_event(&mut state, asked.clone(), NOW);
        assert!(state.runs(3));
        let mut paused = running();
        take(&mut paused, Order::Pause);
        apply_event(&mut paused, asked, NOW);
        assert!(!paused.runs(3), "a pause holds that too");
    }

    #[test]
    fn a_stop_takes_the_issue_off_and_lists_it() {
        let mut state = running();
        start(&mut state, run_of(1));
        take(&mut state, Order::Stop { issue: 1 });
        assert_eq!(items(&state), [(1, ItemKind::Stopped)]);
        assert!(!state.runs(1));
        let late = Event::Step {
            issue: 1,
            step: Step::Review,
            at: 5,
            transcript: None,
            now: None,
        };
        apply_event(&mut state, late, NOW);
        end(&mut state, 1, Ending::Killed);
        assert_eq!(items(&state), [(1, ItemKind::Stopped)], "once");
        assert_eq!(state.kept.failures, 0, "no failure");
        let text = refused(&mut state, Order::Stop { issue: 1 });
        assert_eq!(text, "#1 no longer runs.");
    }

    #[test]
    fn an_issue_switched_on_by_itself_can_be_taken_back_before_it_runs() {
        let alone = || {
            let mut state = running();
            let entry = Entry::Issue(7);
            take(&mut state, Order::SwitchOn { entry, round: None });
            state
        };
        let stop = || Order::Stop { issue: 7 };
        let mut new = alone();
        take(&mut new, stop());
        assert_eq!(new.kept.entries, running().kept.entries, "as before");
        assert_eq!(items(&new), []);
        // One that ran has its branch from the default one.
        let mut ran = alone();
        ran.steps = Arc::new(Steps::from([(7, vec![step(1, 7, 20)])]));
        take(&mut ran, stop());
        assert_eq!(ran.kept.entries[1], switch(Entry::Issue(7), false));
        // One that a restart goes on with is about to run.
        let mut cut_off = alone();
        cut_off.to_resume = vec![7];
        refused(&mut cut_off, stop());
        // An issue of a milestone goes with that.
        refused(&mut running(), Order::Stop { issue: 1 });
    }

    /// A read that has milestone 4 with this title.
    fn titled(title: &str, issues: Vec<Issue>) -> Snapshot {
        let issues = issues.into_iter().map(|issue| Issue {
            milestone: Some(title.to_owned()),
            ..issue
        });
        let mut read = read(issues.collect(), Vec::new());
        read.milestones = vec![Milestone {
            number: 4,
            title: title.to_owned(),
            url: String::new(),
            description: String::new(),
            open_issues: 1,
            closed_issues: 0,
            due: None,
        }];
        read
    }

    #[test]
    fn a_milestone_with_another_title_keeps_its_switch_and_its_round() {
        let mut state = running();
        state.kept.entries.push(switch(milestone("M2"), true));
        sees(&mut state, titled("M1", vec![issue(1, OWNER)]));
        let known = BTreeMap::from([(4, "M1".to_owned())]);
        assert_eq!(state.kept.milestones, known);
        start(&mut state, run_of(1));
        state.stuck.insert("M1".to_owned(), "why".to_owned());

        sees(&mut state, titled("Better", vec![issue(1, OWNER)]));
        let entries = [milestone("Better"), milestone("M2")].map(|on| switch(on, true));
        assert_eq!(state.kept.entries, entries, "at its old place");
        let round = &state.kept.rounds[0];
        assert_eq!(
            (round.milestone.as_str(), round.branch.as_str()),
            ("Better", ROUND)
        );
        assert_eq!(state.running[0].entry, milestone("Better"));
        assert!(state.stuck.contains_key("Better") && !state.stuck.contains_key("M1"));
        assert_eq!(state.issue(1).unwrap().target, ROUND);
        // A closed milestone is in no read. Its number stays known for when it is open again.
        sees(&mut state, read(Vec::new(), Vec::new()));
        assert_eq!(state.kept.milestones[&4], "Better");
    }

    #[test]
    fn a_title_that_nothing_goes_by_is_not_kept() {
        let mut state = DriverState::default();
        sees(&mut state, titled("M1", vec![issue(1, OWNER)]));
        assert!(state.kept.milestones.is_empty());
    }

    // Failures.

    #[test]
    fn two_failures_in_a_row_pause_the_project() {
        let mut state = running();
        for issue in [1, 2, 3] {
            start(&mut state, run_of(issue));
        }
        fails(&mut state, 1);
        assert_eq!(state.kept.run_state, RunState::Running);
        fails(&mut state, 2);
        assert_eq!(state.kept.run_state, RunState::Pausing, "#3 finishes");
        let listed = [
            (1, ItemKind::Failed),
            (2, ItemKind::Failed),
            (2, ItemKind::Paused),
        ];
        assert_eq!(items(&state), listed);
        // Issues that fail after the pause do not count towards another.
        fails(&mut state, 3);
        assert_eq!(state.kept.run_state, RunState::Paused);
        assert_eq!(state.kept.failures, 0);
        take(&mut state, Order::Resume);
        assert!(state.kept.item(2, ItemKind::Paused).is_none());
        assert!(state.kept.item(2, ItemKind::Failed).is_some());
        start(&mut state, run_of(4));
        fails(&mut state, 4);
        assert_eq!(state.kept.run_state, RunState::Running, "one again");
    }

    #[test]
    fn the_pause_after_two_failures_outlives_what_failed() {
        let mut state = running();
        for issue in [1, 2] {
            start(&mut state, run_of(issue));
            fails(&mut state, issue);
        }
        for issue in [1, 2] {
            let (on, words) = (None, false);
            take(&mut state, Order::GivenBack { issue, on, words });
        }
        assert_eq!(state.kept.run_state, RunState::Paused);
        assert_eq!(items(&state), [(2, ItemKind::Paused)], "it still rests");
        take(&mut state, Order::Resume);
        assert_eq!(items(&state), []);
    }

    #[test]
    fn only_an_issue_that_is_through_ends_the_row_of_failures() {
        let failures = |ending: Ending| {
            let mut state = running();
            start(&mut state, run_of(1));
            fails(&mut state, 1);
            start(&mut state, run_of(2));
            end(&mut state, 2, ending);
            state.kept.failures
        };
        assert_eq!(failures(Ending::Done), 0);
        assert_eq!(failures(Ending::Look("a comment".to_owned())), 0);
        assert_eq!(
            failures(Ending::Stopped(None)),
            1,
            "a question says nothing"
        );
        assert_eq!(failures(Ending::Killed), 1);
    }

    // What waits for the owner.

    #[test]
    fn an_issue_has_one_item_of_each_kind_and_a_repeated_one_keeps_its_time() {
        let mut state = running();
        let look = |reason: &str| Event::Look {
            issue: 1,
            title: "One".to_owned(),
            reason: reason.to_owned(),
        };
        apply_event(&mut state, look("a"), 5);
        apply_event(&mut state, look("a"), 9);
        assert_eq!(state.kept.items.len(), 1);
        assert_eq!(state.kept.items[0].since, 5);
        apply_event(&mut state, look("b"), 9);
        assert_eq!(state.kept.items.len(), 1);
        let item = &state.kept.items[0];
        assert_eq!((item.reason.as_str(), item.since), ("b", 9));
        apply_event(&mut state, Event::Fine { issue: 1 }, 9);
        assert!(state.kept.items.is_empty());
    }

    #[test]
    fn a_new_run_settles_what_the_last_one_left_but_not_a_kept_worktree() {
        let mut state = running();
        let kept = Event::WorktreeKept {
            issue: 1,
            title: "One".to_owned(),
            reason: "work in it".to_owned(),
        };
        apply_event(&mut state, kept, NOW);
        fails(&mut state, 1);
        start(&mut state, run_of(1));
        assert_eq!(items(&state), [(1, ItemKind::WorktreeKept)]);
        apply_event(&mut state, Event::WorktreeGone { issue: 1 }, NOW);
        assert_eq!(items(&state), []);
    }

    #[test]
    fn a_kept_worktree_the_owner_took_off_the_list_stays_off() {
        let mut state = running();
        let kept = Event::WorktreeKept {
            issue: 1,
            title: "One".to_owned(),
            reason: "work in it".to_owned(),
        };
        apply_event(&mut state, kept.clone(), NOW);
        let dismiss = Order::Dismiss {
            issue: Some(1),
            kind: ItemKind::WorktreeKept,
        };
        take(&mut state, dismiss.clone());
        apply_event(&mut state, kept, NOW);
        assert_eq!(items(&state), [(1, ItemKind::WorktreeSeen)]);
        refused(&mut state, dismiss);
    }

    #[test]
    fn what_only_the_owner_can_let_land_cannot_be_taken_off_the_list() {
        let mut state = running();
        end(&mut state, 1, Ending::Look("a comment".to_owned()));
        let dismiss = |kind| Order::Dismiss {
            issue: Some(1),
            kind,
        };
        refused(&mut state, dismiss(ItemKind::Look));
        let text = refused(&mut state, dismiss(ItemKind::Failed));
        assert_eq!(text, "It is settled already.");
        fails(&mut state, 1);
        take(&mut state, dismiss(ItemKind::Failed));
        assert_eq!(items(&state), [(1, ItemKind::Look)]);
        let approve = Order::Approve {
            issue: 1,
            pr: 9,
            word: word("a"),
        };
        take(&mut state, approve);
        assert_eq!(items(&state), []);
        assert_eq!(state.kept.approved[&9], word("a"));
    }

    /// The owner's word for `head`, given when one finding was open.
    fn word(head: &str) -> Approval {
        Approval {
            head: head.to_owned(),
            said: Said {
                others: 0,
                threads: 1,
            },
        }
    }

    #[test]
    fn the_owners_word_moves_along_only_from_the_head_they_gave_it_for() {
        let mut state = running();
        state.kept.approved = BTreeMap::from([(9, word("a"))]);
        let carried = |pr, from: &str, to: &str| Event::Carried {
            pr,
            from: from.to_owned(),
            to: to.to_owned(),
        };
        apply_event(&mut state, carried(9, "other", "x"), NOW);
        apply_event(&mut state, carried(10, "a", "x"), NOW);
        assert_eq!(state.kept.approved, BTreeMap::from([(9, word("a"))]));
        apply_event(&mut state, carried(9, "a", "a+m"), NOW);
        assert_eq!(state.kept.approved, BTreeMap::from([(9, word("a+m"))]));
    }

    #[test]
    fn an_issue_given_back_goes_on_even_when_nothing_was_on() {
        let mut state = DriverState::default();
        fails(&mut state, 7);
        let order = Order::GivenBack {
            issue: 7,
            on: Some(Entry::Issue(7)),
            words: false,
        };
        take(&mut state, order.clone());
        assert_eq!(items(&state), []);
        assert_eq!(state.kept.run_state, RunState::Running);
        // What the owner paused stays paused.
        let mut paused = running();
        take(&mut paused, Order::Pause);
        take(&mut paused, order);
        assert_eq!(paused.kept.run_state, RunState::Paused);
    }

    #[test]
    fn a_round_given_back_knows_whether_the_owner_wrote_something() {
        let mut state = running();
        state.kept.rounds = vec![Round {
            pr: Some(50),
            ..Round::new("M1", ROUND, 1)
        }];
        let flags = |state: &DriverState| {
            let round = &state.kept.rounds[0];
            (round.changes_asked, round.without_words)
        };
        // The last word counts, as long as nothing has begun.
        for words in [false, true, false] {
            let (issue, on) = (50, None);
            take(&mut state, Order::GivenBack { issue, on, words });
            assert_eq!(flags(&state), (true, !words));
        }
        let own = Running {
            own: true,
            ..run_of(50)
        };
        start(&mut state, own);
        assert_eq!(flags(&state), (false, false));
    }

    #[test]
    fn a_talk_ends_with_its_own_task_and_a_terminal_only_by_the_owner() {
        let mut state = running();
        let talk = |terminal| Talk {
            issue: 1,
            transcript: "implement-1.jsonl".to_owned(),
            since: 3,
            terminal,
        };
        take(&mut state, Order::Talk(talk(false)));
        assert!(state.works());
        take(&mut state, Order::Stop { issue: 1 });
        assert!(state.talk(1).is_some(), "its session still ends");
        take(&mut state, Order::Talk(talk(true)));
        assert_eq!(state.talks.len(), 1);
        assert!(!state.works(), "the owner sits in front of it");
        let text = refused(&mut state, Order::Stop { issue: 1 });
        assert!(text.contains("open in a terminal"), "{text}");
        take(&mut state, Order::TalkEnded { issue: 1 });
        assert_eq!(state.talks, []);
    }

    #[test]
    fn only_a_running_issue_keeps_the_pc_awake() {
        let mut state = running();
        assert!(!state.works());
        start(&mut state, run_of(1));
        assert!(state.works() && !state.waits_for_ci());
        let ci = Event::Step {
            issue: 1,
            step: Step::Ci,
            at: 5,
            transcript: None,
            now: None,
        };
        apply_event(&mut state, ci, NOW);
        assert!(state.works() && state.waits_for_ci());
        end(&mut state, 1, Ending::Done);
        assert!(!state.works());
    }

    // Rounds.

    #[test]
    fn a_merged_round_is_over_and_its_milestone_goes_off() {
        let mut state = running();
        state.kept.rounds[0].pr = Some(50);
        fails(&mut state, 50);
        let merged = round_pr(|pr| {
            pr.state = PrState::Merged;
            pr.merged_at = Some(77);
        });
        sees(&mut state, read(Vec::new(), vec![merged]));
        let round = &state.kept.rounds[0];
        assert_eq!(round.merged_at, Some(77), "the owner merged it on GitHub");
        assert!(!state.kept.is_on(&milestone("M1")));
        assert_eq!(items(&state), []);
        assert_eq!(state.kept.run_state, RunState::Idle);
        assert_eq!(state.kept.round("M1"), None);
    }

    #[test]
    fn a_pr_that_nobody_noted_is_found_by_its_branch() {
        let mut state = running();
        sees(&mut state, read(Vec::new(), vec![round_pr(|_| {})]));
        assert_eq!(state.kept.rounds[0].pr, Some(50));
        // Somebody else's branch of the same name in a fork is none of it.
        let mut state = running();
        let fork = round_pr(|pr| pr.from_fork = true);
        sees(&mut state, read(Vec::new(), vec![fork]));
        assert_eq!(state.kept.rounds[0].pr, None);
    }

    #[test]
    fn a_pr_the_owner_closed_leaves_what_landed_and_takes_the_milestone_off() {
        let mut state = running();
        state.kept.rounds[0].pr = Some(50);
        state.kept.rounds[0].finished_head = Some("r0".to_owned());
        sees(&mut state, read(Vec::new(), vec![round_pr(|_| {})]));
        assert!(state.is_ready(&state.kept.rounds[0]));
        sees(&mut state, read(Vec::new(), Vec::new()));
        let round = &state.kept.rounds[0];
        assert!(round.is_open());
        assert_eq!((round.pr, &round.finished_head), (None, &None));
        assert!(!state.kept.is_on(&milestone("M1")));
    }

    #[test]
    fn a_pr_the_driver_just_opened_may_take_a_moment_to_show() {
        let mut state = running();
        sees(&mut state, read(Vec::new(), Vec::new()));
        let event = Event::RoundPr {
            branch: ROUND.to_owned(),
            pr: 50,
        };
        apply_event(&mut state, event, NOW);
        sees(&mut state, read(Vec::new(), Vec::new()));
        assert_eq!(state.kept.rounds[0].pr, Some(50));
        assert!(state.kept.is_on(&milestone("M1")));
    }

    #[test]
    fn a_round_whose_branch_somebody_deleted_is_over() {
        let mut state = running();
        let bare = snapshot(vec![issue(1, OWNER)], Vec::new());
        sees(&mut state, bare.clone());
        assert_eq!(state.kept.rounds[0].discarded_at, Some(NOW));
        assert!(!state.kept.is_on(&milestone("M1")));
        // GitHub may take a moment to show a new one.
        let mut state = running();
        state.kept.rounds[0].created_at = NOW - 5;
        sees(&mut state, bare);
        assert!(state.kept.rounds[0].is_open());
    }

    #[test]
    fn a_round_the_owner_threw_away_forgets_what_its_issues_did() {
        let mut state = running();
        state.steps = Arc::new(BTreeMap::from([(1, vec![step(1, 1, 20)])]));
        sees(&mut state, read(vec![issue(1, OWNER)], Vec::new()));
        assert!(state.last_step(1).is_some());
        fails(&mut state, 1);
        let discard = Order::Discard {
            branch: ROUND.to_owned(),
        };
        take(&mut state, discard);
        assert_eq!(items(&state), []);
        assert_eq!(state.last_step(1), None, "it starts from nothing");
        assert!(last_steps(&state).is_empty());
        let mut steps = (*state.steps).clone();
        steps.get_mut(&1).unwrap().push(step(2, 1, NOW + 1));
        state.steps = Arc::new(steps);
        assert_eq!(state.last_step(1).unwrap().id, 2, "a new run counts");
    }

    #[test]
    fn what_a_restart_was_to_go_on_with_goes_with_its_round() {
        let mut state = running();
        let elsewhere = Issue {
            milestone: None,
            ..issue(2, OWNER)
        };
        sees(&mut state, read(vec![issue(1, OWNER), elsewhere], vec![]));
        state.kept.rounds[0].pr = Some(50);
        state.kept.run_state = RunState::Paused;
        state.to_resume = vec![1, 2, 50];
        let branch = ROUND.to_owned();
        take(&mut state, Order::Discard { branch });
        assert_eq!(state.to_resume, [2]);
    }

    #[test]
    fn a_round_is_ready_only_with_the_head_that_passed() {
        let is_ready = |round: &dyn Fn(&mut Round), pr: &dyn Fn(&mut PullRequest), past_gate| {
            let mut on = Round {
                pr: Some(50),
                finished_head: Some("r0".to_owned()),
                ..Round::new("M1", ROUND, 10)
            };
            round(&mut on);
            on.is_ready(&read(Vec::new(), vec![round_pr(|on| pr(on))]), past_gate)
        };
        let ready =
            |round: &dyn Fn(&mut Round), pr: &dyn Fn(&mut PullRequest)| is_ready(round, pr, true);
        assert!(ready(&|_| {}, &|_| {}));
        assert!(!ready(&|_| {}, &|pr| pr.head_commit = "r1".to_owned()));
        assert!(!ready(&|_| {}, &|pr| pr.draft = true));
        assert!(!ready(&|round| round.changes_asked = true, &|_| {}));
        // The driver only brought it up to date: with CI green the owner may merge.
        let updated = |round: &mut Round| {
            round.updated = true;
            round.finished_head = Some("before".to_owned());
        };
        assert!(ready(&updated, &|_| {}));
        assert!(!ready(&updated, &|pr| pr.ci = CiStatus::Pending));
        // Nor before the gate passed there. On the head that is through it did.
        assert!(!is_ready(&updated, &|_| {}, false));
        assert!(is_ready(&|_| {}, &|_| {}, false));
    }

    #[test]
    fn a_round_the_owner_takes_as_it_is_needs_only_its_checks() {
        let mut state = running();
        state.kept.rounds[0].pr = Some(50);
        state.kept.rounds[0].finished_head = Some("r0".to_owned());
        let draft = round_pr(|pr| pr.draft = true);
        sees(&mut state, read(Vec::new(), vec![draft]));
        let look = Ending::Look("1 of 2 issues are in it".to_owned());
        end(&mut state, 50, look);
        // Also when the milestone was switched off, and with it everything.
        take(
            &mut state,
            Order::SwitchOff {
                entry: Entry::Milestone("M1".to_owned()),
            },
        );
        assert_eq!(state.kept.run_state, RunState::Idle);
        take(&mut state, Order::Accept { pr: 50 });
        assert_eq!(items(&state), []);
        assert_eq!(state.kept.run_state, RunState::Running);
        assert!(state.kept.is_on(&Entry::Milestone("M1".to_owned())));
        let round = &state.kept.rounds[0];
        assert!(round.accepted && round.updated);
        // Where GitHub has no drafts, the PR would look ready before its checks are through.
        let pending = round_pr(|pr| pr.ci = CiStatus::Pending);
        assert!(!round.is_ready(&read(Vec::new(), vec![pending]), true));
        // It holds when more lands.
        let landed = Event::Landed {
            branch: ROUND.to_owned(),
        };
        apply_event(&mut state, landed, NOW);
        assert!(state.kept.rounds[0].accepted);
        refused(&mut state, Order::Accept { pr: 7 });
    }

    #[test]
    fn something_new_in_the_round_needs_its_own_work_again() {
        let mut state = running();
        let updated = Order::Updated {
            branch: ROUND.to_owned(),
        };
        take(&mut state, updated);
        assert!(state.kept.rounds[0].updated);
        let landed = Event::Landed {
            branch: ROUND.to_owned(),
        };
        apply_event(&mut state, landed, NOW);
        assert!(!state.kept.rounds[0].updated, "CI alone is not enough");
    }

    // Reads.

    #[test]
    fn a_failed_read_keeps_what_was_there() {
        let mut state = running();
        sees(&mut state, read(vec![issue(1, OWNER)], Vec::new()));
        let before = state.clone();
        let error = ReadError {
            text: "cannot reach GitHub".to_owned(),
            offline: true,
        };
        let failed = Read {
            result: Err(error.clone()),
            epoch: 0,
        };
        apply_read(&mut state, failed, NOW);
        assert_eq!(state.read_error, Some(error));
        assert_eq!(state.snapshot, before.snapshot);
        sees(&mut state, read(vec![issue(1, OWNER)], Vec::new()));
        assert_eq!(state.read_error, None);
    }

    #[test]
    fn a_sign_in_github_no_longer_takes_is_told_from_a_refusal() {
        assert!(is_signed_out(
            "cannot read o/r: GitHub answered 401 Unauthorized: Bad credentials"
        ));
        assert!(is_signed_out(
            "`gh auth token` failed: no oauth token found"
        ));
        assert!(!is_signed_out(
            "GitHub answered 403 Forbidden: Resource not accessible"
        ));
    }

    #[test]
    fn a_read_settles_what_github_decided_meanwhile() {
        let asks = |label: &str| Issue {
            labels: vec![label.to_owned()],
            ..issue(1, OWNER)
        };
        let mut state = running();
        sees(&mut state, read(vec![asks(NEEDS_DESIGN)], Vec::new()));
        end(&mut state, 1, Ending::Stopped(Some("Which?".to_owned())));
        fails(&mut state, 2);
        let both = vec![asks(NEEDS_DESIGN), issue(2, OWNER)];
        sees(&mut state, read(both, Vec::new()));
        assert_eq!(state.kept.items.len(), 2, "both still wait");
        // The label is gone, and #2 is closed.
        sees(&mut state, read(vec![asks("bug")], Vec::new()));
        assert_eq!(items(&state), []);
    }

    #[test]
    fn an_issue_by_itself_is_over_when_it_closes() {
        let mut state = running();
        state.kept.entries = vec![switch(Entry::Issue(7), true)];
        sees(&mut state, read(vec![issue(7, OWNER)], Vec::new()));
        assert!(state.kept.is_on(&Entry::Issue(7)));
        sees(&mut state, read(Vec::new(), Vec::new()));
        assert_eq!(state.kept.entries, []);
        assert_eq!(state.kept.run_state, RunState::Idle);
    }

    #[test]
    fn an_issue_that_landed_needs_nothing_from_the_owner() {
        let mut state = running();
        state.steps = Arc::new(BTreeMap::from([(1, vec![step(1, 1, 20)])]));
        fails(&mut state, 1);
        let merged = PullRequest {
            state: PrState::Merged,
            base_branch: ROUND.to_owned(),
            head_branch: "issue/1-x".to_owned(),
            ..green_pr(101)
        };
        sees(&mut state, read(vec![issue(1, OWNER)], vec![merged]));
        assert!(state.issue(1).unwrap().landed);
        assert_eq!(items(&state), []);
    }

    #[test]
    fn an_approval_goes_with_its_pr() {
        let mut state = running();
        state.kept.approved = BTreeMap::from([(9, word("a")), (10, word("b"))]);
        sees(&mut state, read(Vec::new(), vec![green_pr(10)]));
        assert_eq!(state.kept.approved, BTreeMap::from([(10, word("b"))]));
    }

    #[test]
    fn a_pr_with_checks_ends_the_memory_of_a_repository_without_any() {
        let mut state = running();
        for round in [true, false] {
            apply_event(&mut state, Event::NoChecks { round }, NOW);
        }
        let none = NoChecks {
            round: true,
            default: true,
        };
        let bare = round_pr(|pr| pr.ci = CiStatus::None);
        sees(&mut state, read(Vec::new(), vec![bare]));
        assert_eq!(state.kept.no_checks, none);
        sees(&mut state, read(Vec::new(), vec![round_pr(|_| {})]));
        assert!(state.kept.no_checks.round && !state.kept.no_checks.default);
    }

    #[test]
    fn a_milestone_that_cannot_go_on_says_why_until_it_can() {
        let mut state = running();
        let stuck = |reason: Option<&str>| Event::Stuck {
            milestone: "M1".to_owned(),
            reason: reason.map(str::to_owned),
        };
        apply_event(&mut state, stuck(Some("GitHub said no")), NOW);
        assert_eq!(state.stuck["M1"], "GitHub said no");
        apply_event(&mut state, stuck(None), NOW);
        assert!(state.stuck.is_empty());
        // What was wrong with a branch is over with the branch.
        apply_event(&mut state, stuck(Some("GitHub said no")), NOW);
        let again = Order::SwitchOn {
            entry: milestone("M1"),
            round: Some(Round::new("M1", "milestone/m1-2", 20)),
        };
        take(&mut state, again);
        assert!(state.stuck.is_empty());
    }

    // Letting an issue go on.

    #[test]
    fn a_hand_back_says_why_the_driver_could_not_take_the_issue() {
        let mut state = running();
        assert!(cannot_continue(&state, 1, OWNER).is_some(), "not read yet");
        let with = |number, change: fn(&mut Issue)| {
            let mut issue = issue(number, OWNER);
            change(&mut issue);
            issue
        };
        let landed = PullRequest {
            state: PrState::Merged,
            base_branch: ROUND.to_owned(),
            head_branch: "issue/8-x".to_owned(),
            ..green_pr(108)
        };
        let open = PullRequest {
            head_branch: "issue/1-x".to_owned(),
            ..green_pr(101)
        };
        state.steps = Arc::new(BTreeMap::from([
            (1, vec![step(1, 1, 20)]),
            (8, vec![step(2, 8, 20)]),
        ]));
        let issues = vec![
            with(1, |issue| issue.assignees = vec!["Owner".to_owned()]),
            with(2, |issue| issue.author = Some("alice".to_owned())),
            with(3, |issue| issue.assignees = vec!["alice".to_owned()]),
            with(4, |issue| issue.labels = vec![IDEA.to_owned()]),
            with(5, |issue| issue.assignees = vec![OWNER.to_owned()]),
            with(6, |issue| issue.labels = vec![NEEDS_DESIGN.to_owned()]),
            issue(8, OWNER),
        ];
        sees(
            &mut state,
            read(issues, vec![open, landed, round_pr(|_| {})]),
        );
        let why = |number| cannot_continue(&state, number, OWNER);
        for fine in [1, 6, 50] {
            assert_eq!(why(fine), None, "#{fine}");
        }
        for (number, words) in [
            (2, "written by someone else"),
            (3, "assigned to alice"),
            (4, "labelled idea"),
            (5, "never worked on"),
            (8, "has landed"),
            (9, "is not open"),
            (101, "is the PR of #1"),
        ] {
            let why = why(number).unwrap();
            assert!(why.contains(words), "{why}");
        }
    }

    // Names.

    #[test]
    fn a_round_is_named_after_its_milestone_and_no_two_have_the_same_name() {
        let names = round_names("M54 Physics: forces", 7, &[]);
        assert_eq!(names[0], "milestone/m54-physics-forces");
        assert_eq!(names[1], "milestone/m54-physics-forces-2");
        assert_eq!(round_names("???", 7, &[])[0], "milestone/7");
        let used = [Round::new("M1", ROUND, 10)];
        let names = round_names("M1", 7, &used);
        assert_eq!(names[0], "milestone/m1-2");
        // GitHub may have used one before afterhours did.
        let mut read = read(Vec::new(), Vec::new());
        assert_eq!(free_name(names.clone(), &read), Some(names[0].clone()));
        read.branches
            .insert("milestone/m1-2".to_owned(), level("x"));
        let old = PullRequest {
            head_branch: "milestone/m1-3".to_owned(),
            state: PrState::Merged,
            ..green_pr(3)
        };
        read.prs.push(old);
        assert_eq!(free_name(names, &read).as_deref(), Some("milestone/m1-4"));
    }

    /// What is on GitHub when milestone `title` is open and so is #3, a PR from branch `head`.
    fn with_pr_from(title: &str, head: &str) -> Snapshot {
        let mut found = read(Vec::new(), Vec::new());
        found.milestones.push(Milestone {
            number: 7,
            title: title.to_owned(),
            url: String::new(),
            description: String::new(),
            open_issues: 1,
            closed_issues: 0,
            due: None,
        });
        found.prs.push(PullRequest {
            head_branch: head.to_owned(),
            ..green_pr(3)
        });
        found
    }

    #[test]
    fn a_milestone_somebody_already_works_on_in_one_branch_is_found() {
        let title = "M54 Physics";
        let other = |head: &str| taken_elsewhere(title, &with_pr_from(title, head), &[]);
        assert_eq!(other("milestone/m54-physics"), Some(3));
        assert_eq!(other("milestone/m54-forces"), Some(3), "the same code");
        assert_eq!(other("milestone/m5-physics"), None);
        assert_eq!(other("issue/54-physics"), None);
        let own = [Round::new(title, "milestone/m54-physics", 10)];
        let found = with_pr_from(title, "milestone/m54-physics");
        assert_eq!(taken_elsewhere(title, &found, &own), None);
    }

    #[test]
    fn a_first_word_that_is_no_code_does_not_make_two_milestones_one() {
        let taken = |title: &str, head: &str| {
            let found = with_pr_from(title, head);
            taken_elsewhere(title, &found, &[])
        };
        assert_eq!(taken("Release 2", "milestone/release-1"), None);
        assert_eq!(taken("Release 1", "milestone/release-1"), Some(3));
        assert_eq!(taken("Release 1", "milestone/release-10"), None);
        assert_eq!(taken("???", "milestone/7"), Some(3), "by its number");
    }

    #[test]
    fn entries_round_trip_as_text() {
        for entry in [milestone("M54 Physics"), Entry::Issue(1043)] {
            assert_eq!(Entry::from(entry.to_string().as_str()), entry);
        }
        assert_eq!(Entry::from("#1 priority"), milestone("#1 priority"));
    }
}
