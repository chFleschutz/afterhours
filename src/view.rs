//! What the window shows of one project: pure functions from the driver's state to the types of
//! the page ([`crate::model`]). The page decides nothing, so everything it shows or offers is
//! decided here: each issue's one status with its reason, what the owner can do about it, where
//! a milestone is and what waits for the owner.
//!
//! What the driver does next is not decided here. The statuses come from the very functions the
//! driver goes by ([`picker::held`], [`picker::back_at`], [`picker::own_work_due`],
//! [`landing::gate_for`]), so what the owner reads is what happens.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::changes::Changed;
use crate::github::{CiStatus, Issue, MergeState, PrState, PullRequest, Remark, Snapshot};
use crate::landing::{self, Landing};
use crate::model::{
    Action, Activity, ChangedChecks, ChangedFile, Checks, Finding, Fix, IssueRow, Milestone,
    Moment, MomentKind, Phase, Pr, Problem, ProblemKind, Project, ProjectSettings, Status, Step,
    StepOutcome, StepView, Subject, TalkView, Turn, TurnKind, Work,
};
use crate::picker::{self, Busy, Held, IDEA, NEEDS_DESIGN, Scene, open_pr};
use crate::state::{
    Approval, DriverState, Entry, Item, ItemKind, PAUSED_AFTER_FAILURES, Round, RunState, Running,
    STOPPED_BY_OWNER, cannot_continue, is_signed_out, last_steps, taken_elsewhere,
};
use crate::store::{Outcome, StepRecord};
use crate::transcript;

/// How many lines of a milestone's history the window gets.
const HISTORY: usize = 50;

/// Of an issue whose PR is through and only has to go into the milestone's branch.
const LANDS_NEXT: &str = "Goes into the milestone's branch next";
/// The same while its milestone is off.
const LANDS_LATER: &str = "Goes into the milestone's branch once that runs";
/// Of an issue the owner let go on.
const GOES_ON: &str = "Goes on when a place is free";
/// Of an issue that ran when afterhours ended.
const GOES_ON_BY_ITSELF: &str = "Goes on where it was";
/// The same while the project is paused.
const GOES_ON_AT_RESUME: &str = "Goes on when you resume";
/// Of an issue that has not run yet, in a project that is paused.
const STARTS_AT_RESUME: &str = "Starts when you resume";
/// Of an issue that could run while the round's own work changes its branch.
const AFTER_OWN_WORK: &str = "Waits for the milestone's pull request";
/// Of the own work while issues of the milestone can still run.
const AFTER_ISSUES: &str = "Waits for the milestone's issues";
/// Of an issue whose step failed, once the owner took it off their list.
const STEP_FAILED: &str = "Its last step failed";

/// What the driver's state does not say.
#[derive(Debug, Clone, Copy)]
pub struct About<'a> {
    /// `owner/name` as the checkout spells it: the project's id, and its name until GitHub was
    /// read.
    pub repo: &'a str,
    /// The owner's login.
    pub owner: &'a str,
    /// When the owner last looked: a milestone that merged since then still shows.
    pub left_at: Option<u64>,
}

/// The project as the window shows it. Its `path` and `settings` are the app's to fill in.
pub fn project(state: &DriverState, about: &About) -> Project {
    let snapshot = state.snapshot.as_deref();
    let repo = snapshot.map_or(about.repo, |read| &read.repo.name);
    let mut project = Project {
        id: about.repo.to_lowercase(),
        name: repo.rsplit('/').next().unwrap_or(repo).to_owned(),
        repo: Some(repo.to_owned()),
        path: String::new(),
        default_branch: snapshot
            .map(|read| read.repo.default_branch.clone())
            .unwrap_or_default(),
        activity: activity(state),
        paused_because: paused_because(state),
        problems: problems(state, repo),
        read_at: snapshot.map(|read| read.at),
        milestones: Vec::new(),
        loose: Vec::new(),
        settings: ProjectSettings::default(),
    };
    if let Some(snapshot) = snapshot {
        let log = last_steps(state);
        let busy = busy(state);
        let eye = Eye {
            state,
            snapshot,
            scene: Scene {
                snapshot,
                kept: &state.kept,
                owner: about.owner,
                log: &log,
                busy: &busy,
            },
            left_at: about.left_at,
        };
        project.milestones = eye.milestones();
        project.loose = eye.loose(&project.milestones);
    }
    project
}

/// What waits for the owner in `project`, which is [`project`] of the same state, the longest
/// wait first. Problems are not in it: the app has them from [`Project::problems`], with those
/// it found itself.
pub fn turns(state: &DriverState, project: &Project) -> Vec<Turn> {
    let kept = &state.kept;
    let turn = |subject, kind, title: &str, since| Turn {
        project: project.id.clone(),
        subject,
        kind,
        title: title.to_owned(),
        reason: None,
        since,
    };
    let mut turns = Vec::new();
    // What the owner took off the list has the status without the item.
    let mut asks = |row: &IssueRow, subject: Subject, title: &str| {
        let (kind, item) = match row.status {
            Status::Question => (TurnKind::Question, ItemKind::Question),
            Status::Failed => (TurnKind::Failed, ItemKind::Failed),
            Status::Look => (TurnKind::Look, ItemKind::Look),
            _ => return,
        };
        if let Some(item) = kept.item(row.number, item) {
            turns.push(turn(subject, kind, title, item.since));
        }
    };
    let mut merges = Vec::new();
    for milestone in &project.milestones {
        let title = plain(&milestone.name, &milestone.title);
        let subject = || Subject::Milestone(milestone.title.clone());
        if let Some(own) = &milestone.own {
            asks(own, subject(), title);
        }
        if milestone.phase == Phase::Ready {
            let since = milestone.own.as_ref().and_then(|own| own.since);
            merges.push((subject(), title.to_owned(), since));
        }
    }
    let of_milestones = project.milestones.iter().flat_map(|on| &on.issues);
    for row in of_milestones.chain(&project.loose) {
        let title = issue_title(&row.title);
        asks(row, Subject::Issue(row.number), title);
        if row.status == Status::Ready {
            merges.push((Subject::Issue(row.number), title.to_owned(), row.since));
        }
    }
    for (subject, title, since) in merges {
        let since = since.or(project.read_at).unwrap_or_default();
        turns.push(turn(subject, TurnKind::Merge, &title, since));
    }
    for item in &kept.items {
        match item.kind {
            ItemKind::Paused => {
                let why = project.paused_because.as_deref();
                let why = why.unwrap_or(PAUSED_AFTER_FAILURES);
                turns.push(turn(Subject::Project, TurnKind::Paused, why, item.since));
            }
            // By number also for a milestone's own: its round is over by now.
            ItemKind::WorktreeKept => {
                let subject = Subject::Issue(item.issue);
                let title = issue_title(&item.title);
                turns.push(Turn {
                    reason: Some(item.reason.clone()),
                    ..turn(subject, TurnKind::WorktreeKept, title, item.since)
                });
            }
            ItemKind::Astray => turns.push(turn(
                Subject::Issue(item.issue),
                TurnKind::Look,
                &item.reason,
                item.since,
            )),
            _ => {}
        }
    }
    turns.sort_by_key(|turn| turn.since);
    turns
}

/// What runs now in `project`, the one that started first on top.
pub fn working(state: &DriverState, project: &Project) -> Vec<Work> {
    let work = |running: &Running| {
        let (subject, title) = match &running.entry {
            Entry::Milestone(title) if running.own => {
                let (_, name) = milestone_title(title);
                (
                    Subject::Milestone(title.clone()),
                    plain(name, title).to_owned(),
                )
            }
            _ => (
                Subject::Issue(running.issue),
                issue_title(&running.title).to_owned(),
            ),
        };
        Work {
            project: project.id.clone(),
            subject,
            title,
            step: running.step,
            since: running.since,
            now: running.now.clone(),
        }
    };
    state.running.iter().map(work).collect()
}

/// Where the worktree of an issue is, or of a milestone's own work by its PR's number, as far as
/// the run log knows.
pub fn worktree(state: &DriverState, issue: u64) -> Option<PathBuf> {
    let mut steps = state.steps.get(&issue)?.iter().rev();
    steps.find_map(|step| step.worktree.clone())
}

// --- The project ---

fn activity(state: &DriverState) -> Activity {
    match state.kept.run_state {
        // Something the owner asked for lands although nothing is on.
        RunState::Idle if !state.running.is_empty() => Activity::Working,
        RunState::Idle => Activity::Off,
        RunState::Running => Activity::Working,
        RunState::Pausing => Activity::Pausing,
        RunState::Paused => Activity::Paused,
    }
}

/// Names the issues that failed, as long as they still wait for the owner.
fn paused_because(state: &DriverState) -> Option<String> {
    let mut items = state.kept.items.iter();
    let paused = items.find(|item| item.kind == ItemKind::Paused)?;
    let mut failed: Vec<&Item> = state
        .kept
        .items
        .iter()
        .filter(|item| item.kind == ItemKind::Failed && item.since <= paused.since)
        .collect();
    failed.sort_by_key(|item| item.since);
    Some(match failed.as_slice() {
        [.., first, second] => {
            let (first, second) = (first.issue, second.issue);
            format!("#{first} and #{second} failed one after the other")
        }
        _ => paused.reason.clone(),
    })
}

fn problems(state: &DriverState, repo: &str) -> Vec<Problem> {
    let problem = |kind, text: String, fix| Problem { kind, text, fix };
    let mut problems = Vec::new();
    match &state.read_error {
        Some(error) if error.offline => problems.push(problem(
            ProblemKind::Offline,
            "GitHub cannot be reached. The work goes on by itself as soon as it can.".to_owned(),
            Some(Fix::Retry),
        )),
        Some(error) if is_signed_out(&error.text) => problems.push(problem(
            ProblemKind::GhSignedOut,
            "GitHub does not accept your sign-in any more.".to_owned(),
            Some(Fix::SignInGithub),
        )),
        Some(error) => problems.push(problem(
            ProblemKind::NoAccess,
            format!("GitHub does not show {repo}: {}", sentence(&error.text)),
            Some(Fix::Retry),
        )),
        None => {}
    }
    if let Some(error) = &state.log_error {
        problems.push(problem(
            ProblemKind::Storage,
            format!(
                "The project's run log cannot be written: {}",
                sentence(error)
            ),
            Some(Fix::Retry),
        ));
    }
    if state
        .snapshot
        .as_ref()
        .is_some_and(|read| !read.repo.can_push)
    {
        problems.push(problem(
            ProblemKind::NoAccess,
            format!("You cannot write to {repo}, so nothing can run."),
            None,
        ));
    }
    let stuck = state.stuck.iter();
    let stuck = stuck.filter(|(title, _)| state.kept.is_on(&Entry::Milestone((*title).clone())));
    for (_, reason) in stuck {
        problems.push(problem(
            ProblemKind::NoAccess,
            sentence(reason),
            Some(Fix::Retry),
        ));
    }
    problems
}

/// `text` with one full stop at its end.
fn sentence(text: &str) -> String {
    format!("{}.", text.trim_end_matches(['.', ' ']))
}

/// Everything the driver is on or goes on with, and what the owner talks to.
fn busy(state: &DriverState) -> Vec<Busy> {
    let on = |number, (entry, own), talking| Busy {
        number,
        entry,
        own,
        landing: false,
        talking,
    };
    let running = state.running.iter();
    let running = running.map(|run| on(run.issue, (run.entry.clone(), run.own), false));
    let resumes = state.to_resume.iter();
    let resumes = resumes.map(|number| on(*number, state.entry_of(*number), false));
    let talks = state.talks.iter();
    let talks = talks.map(|talk| on(talk.issue, state.entry_of(talk.issue), true));
    running.chain(resumes).chain(talks).collect()
}

// --- Titles ---

/// The code a title begins with, such as `M54`: one to three capitals and a number.
fn code_of(title: &str) -> Option<(&str, &str)> {
    let letters = title.chars().take_while(char::is_ascii_uppercase).count();
    let digits = title.chars().skip(letters);
    let digits = digits.take_while(char::is_ascii_digit).count();
    let (code, rest) = title.split_at(letters + digits);
    let ends = !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_');
    ((1..=3).contains(&letters) && digits > 0 && ends).then_some((code, rest))
}

/// `M54: Physics`, `M54 Physics` and `M54 - Physics` are the code `M54` and `Physics`.
fn milestone_title(title: &str) -> (Option<&str>, &str) {
    let title = title.trim();
    match code_of(title) {
        Some((code, rest)) => (Some(code), without_mark(rest)),
        None => (None, title),
    }
}

/// An issue's title without a code. Only a colon says that it is one: `B2 is not a map` is not.
fn issue_title(title: &str) -> &str {
    match code_of(title.trim()) {
        Some((_, rest)) if rest.starts_with(':') => plain(without_mark(rest), title),
        _ => title,
    }
}

fn without_mark(rest: &str) -> &str {
    rest.trim_start_matches([' ', ':', '-', '\u{2013}', '\u{2014}', '\u{b7}'])
        .trim_end()
}

/// `name`, unless the title is nothing but a code.
fn plain<'a>(name: &'a str, title: &'a str) -> &'a str {
    match name.is_empty() {
        true => title,
        false => name,
    }
}

// --- Statuses ---

/// A status with what goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stand {
    status: Status,
    reason: Option<String>,
    question: Option<String>,
    since: Option<u64>,
    step: Option<Step>,
}

impl Stand {
    fn new(status: Status) -> Self {
        Self {
            status,
            reason: None,
            question: None,
            since: None,
            step: None,
        }
    }

    fn because(mut self, reason: impl ToString) -> Self {
        self.reason = Some(reason.to_string());
        self
    }

    fn since(mut self, at: Option<u64>) -> Self {
        self.since = at;
        self
    }
}

impl From<&Item> for Stand {
    fn from(item: &Item) -> Self {
        let stand = Self::new(match item.kind {
            ItemKind::Question => Status::Question,
            ItemKind::Look => Status::Look,
            ItemKind::Stopped => Status::Stopped,
            _ => Status::Failed,
        });
        Self {
            // The question itself says it.
            reason: (item.kind != ItemKind::Question).then(|| item.reason.clone()),
            question: item.question.clone(),
            since: Some(item.since),
            ..stand
        }
    }
}

impl From<&Running> for Stand {
    fn from(running: &Running) -> Self {
        Self {
            step: Some(running.step),
            since: Some(running.since),
            ..Self::new(Status::Working)
        }
    }
}

/// What the rows of one project are made from.
struct Eye<'a> {
    state: &'a DriverState,
    snapshot: &'a Snapshot,
    /// As the driver sees it, with what goes on after a restart as busy too.
    scene: Scene<'a>,
    left_at: Option<u64>,
}

impl<'a> Eye<'a> {
    fn running(&self, number: u64) -> Option<&'a Running> {
        self.state.running.iter().find(|on| on.issue == number)
    }

    fn steps(&self, number: u64) -> &'a [StepRecord] {
        self.state.steps.get(&number).map_or(&[], Vec::as_slice)
    }

    /// The first of these items the issue has.
    fn item(&self, number: u64, kinds: &[ItemKind]) -> Option<&'a Item> {
        let kept = &self.state.kept;
        kinds.iter().find_map(|kind| kept.item(number, *kind))
    }

    /// Of something that ran when afterhours ended.
    fn interrupted(&self) -> Stand {
        Stand::new(Status::Next).because(match self.state.kept.run_state {
            RunState::Paused => GOES_ON_AT_RESUME,
            _ => GOES_ON_BY_ITSELF,
        })
    }

    fn stand(&self, issue: &Issue) -> Stand {
        self.at_resume(issue.number, self.stand_at_work(issue))
    }

    /// `stand` of an issue or of a round's own work, with the pause of the project: until the
    /// owner resumes it, nothing starts, goes on or lands.
    fn at_resume(&self, number: u64, stand: Stand) -> Stand {
        // What a restart cut off still finishes while the project pauses, and says so itself.
        let cut_off = self.state.to_resume.contains(&number);
        if stand.status != Status::Next || cut_off || !self.rests() {
            return stand;
        }
        let reason = match stand.reason {
            Some(_) => GOES_ON_AT_RESUME,
            None => STARTS_AT_RESUME,
        };
        stand.because(reason)
    }

    /// The project is paused, or will be once what runs is through.
    fn rests(&self) -> bool {
        let run_state = self.scene.kept.run_state;
        matches!(run_state, RunState::Pausing | RunState::Paused)
    }

    /// The issue's status in a project that works. What needs the owner, or holds the issue for
    /// good, comes before what passes by itself.
    fn stand_at_work(&self, issue: &Issue) -> Stand {
        let number = issue.number;
        if let Some(running) = self.running(number) {
            return running.into();
        }
        if issue.landed {
            let landed = landed_pr(issue).and_then(|pr| pr.merged_at);
            return Stand::new(Status::Landed).since(landed);
        }
        if self.state.to_resume.contains(&number) {
            return self.interrupted();
        }
        let kinds = [ItemKind::Question, ItemKind::Failed, ItemKind::Stopped];
        if let Some(item) = self.item(number, &kinds) {
            return item.into();
        }
        // The owner's own talk with its session is no reason to wait for.
        let mut busy = self.scene.busy.to_vec();
        busy.retain(|on| on.number != number);
        let scene = Scene {
            busy: &busy,
            ..self.scene
        };
        let last = scene.log.get(&number);
        let pr = open_pr(issue);
        if pr.is_some_and(|pr| landing::waits_for_merge(issue, pr, &scene)) {
            return Stand::new(Status::Ready).since(last.and_then(|last| last.ended_at));
        }
        if let Some(item) = self.item(number, &[ItemKind::Look]) {
            return item.into();
        }
        if let Some(stand) = pr.and_then(|pr| self.landing(issue, pr, &scene)) {
            return stand;
        }
        if picker::back_at(issue, &scene).is_some() {
            return self.goes(issue, picker::clash(issue, &scene), Some(GOES_ON));
        }
        if let Some(stand) = self.given_up(issue, last) {
            return stand;
        }
        self.goes(issue, picker::held(issue, &scene), None)
    }

    /// An issue whose PR afterhours is through with: nothing but its landing is left.
    fn landing(&self, issue: &Issue, pr: &PullRequest, scene: &Scene) -> Option<Stand> {
        let kept = scene.kept;
        let approved = kept.word_for(pr).is_some();
        if !landing::is_through(scene.log.get(&issue.number), pr)
            || issue.has_label(NEEDS_DESIGN)
            || !approved && picker::back_at(issue, scene).is_some()
        {
            return None;
        }
        let entry = kept.entry_of(issue);
        // What the owner lets land also lands while its milestone is off.
        let on = approved || kept.is_on(&entry);
        let waits = |reason: String| match on {
            true => Stand::new(Status::Waiting).because(reason),
            false => Stand::new(Status::Idle).because(LANDS_LATER),
        };
        if let Some(twin) = landing::unfinished_twin(issue, pr, scene) {
            return Some(waits(Held::SharedPr(twin).to_string()));
        }
        // One that merges into another branch is pointed at the right one first.
        let gate = match pr.base_branch == issue.target {
            true => landing::gate_for(issue, pr, scene),
            false => Landing::Land,
        };
        Some(match gate {
            Landing::Look(reason) => Stand::new(Status::Look).because(reason),
            Landing::Wait(_) => return None,
            _ if on && self.own_runs(&entry) => waits(AFTER_OWN_WORK.to_owned()),
            _ if on => Stand::new(Status::Next).because(LANDS_NEXT),
            _ => Stand::new(Status::Idle).because(LANDS_LATER),
        })
    }

    /// An issue whose last step went wrong and that the owner took off their list. It is still
    /// theirs: the driver leaves an assigned issue alone.
    fn given_up(&self, issue: &Issue, last: Option<&StepRecord>) -> Option<Stand> {
        let last = last?;
        if issue.assignees.is_empty()
            || !self.is_owners(issue)
            || issue.has_label(NEEDS_DESIGN)
            || issue.has_label(IDEA)
        {
            return None;
        }
        let stand = match last.outcome? {
            Outcome::Failed => Stand::new(Status::Failed).because(STEP_FAILED),
            Outcome::Killed => Stand::new(Status::Stopped).because(STOPPED_BY_OWNER),
            Outcome::Done | Outcome::Stopped => return None,
        };
        Some(stand.since(last.ended_at))
    }

    /// Nobody but the owner is assigned.
    fn is_owners(&self, issue: &Issue) -> bool {
        let mut assignees = issue.assignees.iter();
        assignees.all(|login| login.eq_ignore_ascii_case(self.scene.owner))
    }

    /// The status of an issue that starts, or goes on (`next` says so), unless it is `held`.
    fn goes(&self, issue: &Issue, held: Option<Held>, next: Option<&str>) -> Stand {
        let entry = self.scene.kept.entry_of(issue);
        let on = self.scene.kept.is_on(&entry);
        let waits = |reason: String| {
            let status = if on { Status::Waiting } else { Status::Idle };
            Stand::new(status).because(reason)
        };
        match held {
            Some(Held::NeedsDesign) => Stand::new(Status::Decision),
            Some(Held::Assigned(logins)) => {
                let you = |login: &String| match login.eq_ignore_ascii_case(self.scene.owner) {
                    true => "you".to_owned(),
                    false => login.clone(),
                };
                let logins: Vec<String> = logins.iter().map(you).collect();
                let reason = self.stays_the_owners(issue);
                let reason = reason.unwrap_or_else(|| Held::Assigned(logins).to_string());
                Stand::new(Status::Skipped).because(reason)
            }
            Some(held @ (Held::NotByOwner(_) | Held::Idea | Held::Outline | Held::Pr(_))) => {
                Stand::new(Status::Skipped).because(held)
            }
            Some(held @ Held::BlockedElsewhere(_)) => waits(held.to_string()),
            Some(Held::Blocked(blockers)) => waits(self.waits_for(issue, blockers)),
            _ if !on => Stand::new(Status::Idle),
            None if self.is_closed(&entry) => waits(AFTER_OWN_WORK.to_owned()),
            Some(held @ (Held::SameArea(_) | Held::SharedPr(_))) => waits(held.to_string()),
            Some(Held::Busy | Held::Landed) | None => Stand {
                reason: next.map(str::to_owned),
                ..Stand::new(Status::Next)
            },
        }
    }

    /// Why an issue that is assigned to the owner cannot be handed over either, if it cannot.
    fn stays_the_owners(&self, issue: &Issue) -> Option<String> {
        if !self.is_owners(issue) {
            return None;
        }
        match held_when_free(issue, &self.scene)? {
            Held::Pr(number) => {
                let mut prs = self.snapshot.prs.iter();
                let author = prs.find(|pr| pr.number == number)?.author.as_deref();
                let yours =
                    author.is_some_and(|login| login.eq_ignore_ascii_case(self.scene.owner));
                Some(match yours {
                    true => format!("You work on it in #{number}"),
                    false => format!("Assigned to you, and #{number} is open for it"),
                })
            }
            Held::Outline => Some("Assigned to you, and not written out yet".to_owned()),
            _ => None,
        }
    }

    /// What a blocked issue waits for. A wait for something that is not switched on has no end,
    /// so that is said, except of an issue of the same milestone: the two are switched on
    /// together.
    fn waits_for(&self, issue: &Issue, blockers: Vec<u64>) -> String {
        let entry_of = |number: u64| {
            let blocker = self.snapshot.issue(number);
            blocker.map(|blocker| self.scene.kept.entry_of(blocker))
        };
        let entry = Some(self.scene.kept.entry_of(issue));
        let mut off = picker::blockers_off(issue, &self.scene);
        off.retain(|number| entry_of(*number) != entry);
        let on = blockers.into_iter().filter(|number| !off.contains(number));
        let on: Vec<u64> = on.collect();
        let are = if off.len() == 1 { "is" } else { "are" };
        match (on.is_empty(), off.is_empty()) {
            (_, true) => Held::Blocked(on).to_string(),
            (true, _) => format!("{}, which {are} not switched on", Held::Blocked(off)),
            _ => {
                let on = Held::Blocked(on);
                let off: Vec<String> = off.iter().map(|number| format!("#{number}")).collect();
                let off = off.join(", ");
                format!("{on}, and for {off}, which {are} not switched on")
            }
        }
    }

    // --- A round's own work ---

    fn own_runs(&self, entry: &Entry) -> bool {
        let mut busy = self.scene.busy.iter();
        busy.any(|on| on.own && !on.talking && on.entry == *entry)
    }

    fn runs(&self, entry: &Entry) -> bool {
        let mut busy = self.scene.busy.iter();
        busy.any(|on| !on.talking && on.entry == *entry)
    }

    /// Whether the round's own work comes before anything new in it. The driver may know of a
    /// conflict earlier, from its own try to bring the default branch in.
    fn is_due(&self, round: &Round) -> bool {
        picker::own_work_due(round, &self.scene, false).is_some()
    }

    /// Whether the driver starts nothing for this entry because of the round's own work.
    fn is_closed(&self, entry: &Entry) -> bool {
        let Entry::Milestone(title) = entry else {
            return false;
        };
        let round = self.scene.kept.round(title);
        self.own_runs(entry) || round.is_some_and(|round| self.is_due(round))
    }

    /// Whether the owner can merge the round's PR now, and nothing is about to change it.
    fn is_ready(&self, round: &Round) -> bool {
        let entry = Entry::Milestone(round.milestone.clone());
        let begins = self.takes_new() && self.is_due(round);
        // One that was no draft when its own work ended would look ready.
        let asks = round.pr_in(self.snapshot);
        let asks = asks.and_then(|pr| self.item(pr.number, &[ItemKind::Look]));
        self.state.is_ready(round) && !self.own_runs(&entry) && !begins && asks.is_none()
    }

    /// The project is not paused: what can start does.
    fn takes_new(&self) -> bool {
        self.scene.kept.run_state == RunState::Running
    }

    /// The round's own work as a row, once it began.
    fn own(&self, round: &Round) -> Option<IssueRow> {
        let work = round.own_work(self.snapshot)?;
        let number = work.number;
        let began = !self.steps(number).is_empty()
            || self.running(number).is_some()
            || self.scene.busy.iter().any(|on| on.number == number);
        began.then(|| {
            let stand = self.at_resume(number, self.own_stand(round, &work));
            let pr = round.pr_in(self.snapshot);
            let mut row = self.row(&work, stand, pr);
            // The same merge as on the milestone, with the same to know before it.
            row.pr = pr.map(|pr| self.round_pr(round, pr));
            row.actions = self.own_actions(round, &row);
            row
        })
    }

    fn own_stand(&self, round: &Round, work: &Issue) -> Stand {
        let number = work.number;
        if let Some(running) = self.running(number) {
            return running.into();
        }
        if let Some(merged) = round.merged_at {
            return Stand::new(Status::Landed).since(Some(merged));
        }
        if self.state.to_resume.contains(&number) {
            return self.interrupted();
        }
        if let Some(item) = self.item(number, &[ItemKind::Question, ItemKind::Failed]) {
            return item.into();
        }
        // Once nothing is missing there is nothing to decide: its own work comes next, as soon
        // as the milestone is on.
        if let Some(item) = self.item(number, &[ItemKind::Look])
            && let Some(partial) = picker::contents(round, self.snapshot).partial()
        {
            return Stand::from(item).because(partial.reason());
        }
        let last = self.steps(number).last();
        let ended = last.and_then(|last| last.ended_at);
        // Also after a Stop: what passed before is still there to merge.
        if self.is_ready(round) {
            return Stand::new(Status::Ready).since(ended);
        }
        if let Some(item) = self.item(number, &[ItemKind::Stopped]) {
            return item.into();
        }
        let given_back = round.changes_asked;
        match last.and_then(|last| last.outcome) {
            _ if !given_back && work.has_label(NEEDS_DESIGN) => {
                return Stand::new(Status::Decision);
            }
            Some(Outcome::Failed) if !given_back => {
                return Stand::new(Status::Failed).because(STEP_FAILED).since(ended);
            }
            Some(Outcome::Killed) if !given_back => {
                return Stand::new(Status::Stopped)
                    .because(STOPPED_BY_OWNER)
                    .since(ended);
            }
            _ => {}
        }
        let entry = Entry::Milestone(round.milestone.clone());
        match self.scene.kept.is_on(&entry) {
            false => Stand::new(Status::Idle),
            true if !self.is_due(round) || self.runs(&entry) => {
                Stand::new(Status::Waiting).because(AFTER_ISSUES)
            }
            true if given_back => Stand::new(Status::Next).because(GOES_ON),
            true => Stand::new(Status::Next),
        }
    }

    // --- Rows ---

    fn issue(&self, issue: &Issue) -> IssueRow {
        let stand = self.stand(issue);
        let mut row = self.row(issue, stand, open_pr(issue).or(landed_pr(issue)));
        if let Some(pr) = &mut row.pr {
            pr.findings.extend(said_on(issue, self.scene.owner));
        }
        row.actions = self.actions(issue, &row);
        row
    }

    /// The row without its actions.
    fn row(&self, issue: &Issue, stand: Stand, pr: Option<&PullRequest>) -> IssueRow {
        let number = issue.number;
        let talk = self.state.talk(number);
        IssueRow {
            number,
            title: issue.title.clone(),
            url: issue.url.clone(),
            status: stand.status,
            reason: stand.reason,
            question: stand.question,
            since: stand.since,
            step: stand.step,
            pr: pr.map(|pr| pr_view(pr, self.scene.owner)),
            steps: step_views(self.steps(number), self.running(number), pr),
            actions: Vec::new(),
            talk: talk.map(|talk| TalkView {
                transcript: talk.transcript.clone(),
                since: talk.since,
                terminal: talk.terminal,
            }),
        }
    }

    /// What the owner can do while a session runs or answers them; `None` while none does.
    fn while_it_runs(&self, row: &IssueRow) -> Option<Vec<Action>> {
        let mut actions = match (&row.talk, self.running(row.number)) {
            // The window it is open in is the way to it.
            (Some(talk), _) if talk.terminal => Vec::new(),
            (Some(_), _) => vec![Action::Ask, Action::Stop],
            (None, Some(running)) => {
                let session = running.transcript.as_deref();
                match session.is_some_and(|name| !transcript::is_log(name)) {
                    true => vec![Action::Tell, Action::Stop],
                    false => vec![Action::Stop],
                }
            }
            (None, None) => return None,
        };
        if worktree(self.state, row.number).is_some() {
            actions.push(Action::OpenWorktree);
        }
        Some(actions)
    }

    /// The actions on a session that has ended, when there is one, and on its worktree.
    fn on_its_session(&self, number: u64) -> impl Iterator<Item = Action> + use<> {
        let mut steps = self.steps(number).iter();
        // One that a restart cut off goes on by itself.
        let idle = !self.state.to_resume.contains(&number);
        let session =
            idle && steps.any(|step| step.session_id.is_some() && step.worktree.is_some());
        let worktree = worktree(self.state, number).is_some();
        [
            (Action::Ask, session),
            (Action::OpenTerminal, session),
            (Action::OpenWorktree, worktree),
        ]
        .into_iter()
        .filter_map(|(action, can)| can.then_some(action))
    }

    fn actions(&self, issue: &Issue, row: &IssueRow) -> Vec<Action> {
        if let Some(actions) = self.while_it_runs(row) {
            return actions;
        }
        let number = issue.number;
        // The worktree of one that landed is gone.
        if row.status == Status::Landed {
            return Vec::new();
        }
        let kept = self.scene.kept;
        let ran = self.scene.log.contains_key(&number);
        let can_go_on = cannot_continue(self.state, number, self.scene.owner).is_none();
        let listed = |kind| kept.item(number, kind).is_some();
        let mut actions = Vec::new();
        let mut offer = |action, can: bool| {
            if can {
                actions.push(action);
            }
        };
        match row.status {
            Status::Question => {
                offer(Action::Continue, can_go_on);
                offer(Action::Dismiss, true);
            }
            Status::Failed => {
                offer(Action::Continue, can_go_on);
                offer(Action::Dismiss, listed(ItemKind::Failed));
            }
            Status::Look => {
                offer(Action::Continue, can_go_on);
                offer(Action::LandAnyway, self.can_land_anyway(issue));
            }
            Status::Ready => {
                offer(Action::Merge, true);
                offer(Action::RequestChanges, can_go_on);
            }
            Status::Stopped => offer(Action::Continue, can_go_on),
            Status::Decision => offer(
                if ran {
                    Action::Continue
                } else {
                    Action::Decide
                },
                can_go_on,
            ),
            Status::Idle if ran => offer(Action::Continue, can_go_on),
            Status::Idle => {
                // Waiting for something that never runs, it would only look switched on.
                let begins = picker::blockers_off(issue, &self.scene).is_empty();
                offer(Action::Run, self.snapshot.repo.can_push && begins);
            }
            // Only once it ran is there something to go on with.
            Status::Skipped if ran => offer(Action::Continue, can_go_on),
            Status::Skipped => {
                let mine = !issue.assignees.is_empty() && self.is_owners(issue);
                offer(Action::Take, mine && can_be_taken(issue, &self.scene));
            }
            Status::Next | Status::Waiting => {
                // One that was switched on by itself and does not run yet can go off again.
                let alone = kept.is_on(&Entry::Issue(number));
                let cut_off = self.state.to_resume.contains(&number);
                offer(Action::Stop, alone && !cut_off);
            }
            Status::Working | Status::Landed => {}
        }
        actions.extend(self.on_its_session(number));
        actions
    }

    /// Whether the owner's word is all that keeps the PR from landing.
    fn can_land_anyway(&self, issue: &Issue) -> bool {
        let Some(pr) = open_pr(issue) else {
            return false;
        };
        let mut kept = self.scene.kept.clone();
        let word = Approval {
            head: pr.head_commit.clone(),
            said: landing::said(issue, pr, self.scene.owner),
        };
        kept.approved.insert(pr.number, word);
        let scene = Scene {
            kept: &kept,
            busy: &[],
            ..self.scene
        };
        let gate = landing::gate_for(issue, pr, &scene);
        !matches!(gate, Landing::Look(_) | Landing::Wait(_))
    }

    fn own_actions(&self, round: &Round, row: &IssueRow) -> Vec<Action> {
        if let Some(actions) = self.while_it_runs(row) {
            return actions;
        }
        let mut actions = match row.status {
            Status::Landed => return Vec::new(),
            Status::Question => vec![Action::Continue, Action::Dismiss],
            Status::Failed => {
                let listed = self.item(row.number, &[ItemKind::Failed]).is_some();
                let dismiss = listed.then_some(Action::Dismiss);
                [Action::Continue].into_iter().chain(dismiss).collect()
            }
            Status::Stopped | Status::Decision => vec![Action::Continue],
            Status::Look => vec![Action::LandAnyway, Action::RequestChanges],
            Status::Ready => vec![Action::Merge, Action::RequestChanges],
            _ => Vec::new(),
        };
        // What passed before is still there, also when the session on it asks or failed.
        if self.is_ready(round) && !actions.contains(&Action::Merge) {
            actions.push(Action::Merge);
        }
        actions.extend(self.on_its_session(row.number));
        actions
    }

    // --- Milestones ---

    /// The milestones the window shows: GitHub's open ones with something to do, and before
    /// them those GitHub closed that still have a branch, or whose PR merged since the owner
    /// last looked.
    fn milestones(&self) -> Vec<Milestone> {
        let listed = |title: &str| self.snapshot.milestone(title).is_some();
        let shows = |round: &Round| round.is_open() || self.is_news(round);
        let mut titles: Vec<&str> = Vec::new();
        for round in &self.scene.kept.rounds {
            let title = round.milestone.as_str();
            if shows(round) && !listed(title) && !titles.contains(&title) {
                titles.push(title);
            }
        }
        for milestone in &self.snapshot.milestones {
            let title = milestone.title.as_str();
            let mut rounds = self.scene.kept.rounds.iter();
            if milestone.open_issues > 0
                || self.issues_in(title).next().is_some()
                || rounds.any(|round| round.milestone == title && shows(round))
            {
                titles.push(title);
            }
        }
        titles.into_iter().map(|on| self.milestone(on)).collect()
    }

    /// Whether the round's PR merged since the owner last looked.
    fn is_news(&self, round: &Round) -> bool {
        let left = self.left_at.unwrap_or(0);
        round.merged_at.is_some_and(|at| at >= left)
    }

    fn issues_in<'t>(&self, title: &'t str) -> impl Iterator<Item = &'a Issue> + use<'a, 't> {
        let issues = self.snapshot.issues.iter();
        issues.filter(move |issue| issue.milestone.as_deref() == Some(title))
    }

    fn milestone(&self, title: &str) -> Milestone {
        let kept = self.scene.kept;
        let entry = Entry::Milestone(title.to_owned());
        let open = kept.round(title);
        let mut merged = kept.rounds.iter().rev();
        let merged = merged.find(|round| round.milestone == title && self.is_news(round));
        let round = open.or(merged);
        let issues = in_order(self.issues_in(title).collect());
        let assigned = issues.iter().filter(|issue| !issue.assignees.is_empty());
        let assigned = assigned.filter(|issue| self.is_owners(issue));
        let assigned: BTreeSet<u64> = assigned.map(|issue| issue.number).collect();
        let issues: Vec<IssueRow> = issues.iter().map(|issue| self.issue(issue)).collect();
        let own = round.and_then(|round| self.own(round));

        let could = picker::can_run(&self.scene, &entry);
        let phase = match open {
            Some(round) => self.phase(round, own.as_ref(), &could, &issues),
            None if merged.is_some() => Phase::Merged,
            None => Phase::Off,
        };
        let refused = self.refused(title, open);
        let starts = could.iter();
        let starts =
            starts.filter(|number| !self.scene.busy.iter().any(|on| on.number == **number));
        let count = |status| issues.iter().filter(|row| row.status == status).count();
        // The driver assigns the owner too, to what it works on: that is not left out.
        let left_out = issues.iter().filter(|row| row.status == Status::Skipped);
        let yours = left_out.filter(|row| assigned.contains(&row.number));
        let known = self.snapshot.milestone(title);
        let pr = round.and_then(|round| Some((round, round.pr_in(self.snapshot)?)));
        let (code, name) = milestone_title(title);
        let mut milestone = Milestone {
            title: title.to_owned(),
            code: code.map(str::to_owned),
            name: name.to_owned(),
            url: match (known, pr) {
                (Some(known), _) => known.url.clone(),
                (None, Some((_, pr))) => pr.url.clone(),
                (None, None) => format!("https://github.com/{}", self.snapshot.repo.name),
            },
            phase,
            total: number(issues.len()),
            landed: number(count(Status::Landed)),
            can_run: match refused {
                Some(_) => 0,
                None => number(starts.count()),
            },
            need_decision: number(count(Status::Decision)),
            yours: number(yours.count()),
            pr: pr.map(|(round, pr)| self.round_pr(round, pr)),
            own,
            refused,
            actions: Vec::new(),
            history: self.history(title),
            issues,
        };
        milestone.actions = self.milestone_actions(&milestone, open);
        milestone
    }

    fn phase(
        &self,
        round: &Round,
        own: Option<&IssueRow>,
        could: &BTreeSet<u64>,
        issues: &[IssueRow],
    ) -> Phase {
        let kept = self.scene.kept;
        let entry = Entry::Milestone(round.milestone.clone());
        let (on, runs) = (kept.is_on(&entry), self.runs(&entry));
        // More of it would change the PR, but only while something can start.
        let more = on && self.takes_new() && !could.is_empty();
        let own_ready = own.is_none_or(|own| own.status == Status::Ready);
        if self.is_ready(round) && own_ready && !runs && !more {
            return Phase::Ready;
        }
        if !on {
            return if runs { Phase::Pausing } else { Phase::Off };
        }
        let landed = issues.iter().any(|row| row.status == Status::Landed);
        if self.own_runs(&entry) || landed && !runs && could.is_empty() {
            return Phase::Finishing;
        }
        Phase::Working
    }

    /// Why the milestone cannot run. One that has its branch can: what GitHub does not take of
    /// it is a problem of the project.
    fn refused(&self, title: &str, open: Option<&Round>) -> Option<String> {
        if open.is_some() {
            return None;
        }
        let repo = &self.snapshot.repo;
        if !repo.can_push {
            return Some(format!("You cannot write to {}", repo.name));
        }
        let pr = taken_elsewhere(title, self.snapshot, &self.scene.kept.rounds)?;
        Some(format!(
            "#{pr} is already open for this milestone, merge or close it first"
        ))
    }

    fn milestone_actions(&self, milestone: &Milestone, open: Option<&Round>) -> Vec<Action> {
        let entry = Entry::Milestone(milestone.title.clone());
        let on = self.scene.kept.is_on(&entry);
        // What a restart is to go on with goes with the round.
        let runs = self.state.running.iter().any(|on| on.entry == entry);
        let mut talks = self.state.talks.iter();
        let busy = runs || talks.any(|talk| self.state.entry_of(talk.issue).0 == entry);
        let own = |action| {
            let own = milestone.own.as_ref();
            own.is_some_and(|own| own.actions.contains(&action))
        };
        let ready = open.is_some_and(|round| self.is_ready(round));
        let is = |phase| milestone.phase == phase;
        // With something in its branch, Run brings that to its PR also when nothing else can.
        let unfinished = open.is_some() && milestone.landed > 0 && !ready;
        let listed = self.snapshot.milestone(&milestone.title).is_some();
        // One that ends what runs can go on instead.
        let can =
            unfinished || is(Phase::Pausing) || (listed || open.is_some()) && milestone.can_run > 0;
        // In a paused project Run lets it go on, whether the milestone itself is on or off.
        let resumes = on && self.rests() && !is(Phase::Ready);
        let run = milestone.refused.is_none() && (!on && can || resumes);
        // Nothing begins in a project that is paused.
        let still = !on || self.scene.kept.run_state == RunState::Paused;
        [
            (Action::Merge, ready),
            (Action::LandAnyway, own(Action::LandAnyway)),
            (Action::RequestChanges, is(Phase::Ready)),
            (Action::Ask, is(Phase::Ready) && own(Action::Ask)),
            (Action::Run, run),
            (Action::Pause, on && !is(Phase::Ready)),
            // A milestone that is on could begin with the next issue any moment.
            (
                Action::Discard,
                open.is_some() && !busy && (still || is(Phase::Ready)),
            ),
        ]
        .into_iter()
        .filter_map(|(action, can)| can.then_some(action))
        .collect()
    }

    /// The round's PR, with the decisions of its issues' PRs.
    fn round_pr(&self, round: &Round, pr: &PullRequest) -> Pr {
        let mut decided = Vec::new();
        for (issue, landed) in self.landings(round) {
            for mut decision in landing::pr_facts(&landed.body).decided {
                decision.issue = Some(issue);
                decided.push(decision);
            }
        }
        let mut view = pr_view(pr, self.scene.owner);
        decided.append(&mut view.decided);
        view.decided = decided;
        view.before_merging = landing::before_merging(pr, &self.landings(round));
        let changed = self.state.changed_checks(&round.branch).into_iter();
        view.changed_checks = changed.map(changed_view).collect();
        view
    }

    /// The PRs that merged into the round's branch, the first on top, each with its issue. One
    /// may belong to none: the owner can merge there too.
    fn landings(&self, round: &Round) -> Vec<(u64, &'a PullRequest)> {
        landing::landings(self.snapshot, &round.branch)
    }

    /// The open issues that belong to none of `milestones`. An idea is no planned work, unless
    /// something became of it.
    fn loose(&self, milestones: &[Milestone]) -> Vec<IssueRow> {
        let shown = |issue: &&Issue| {
            let title = issue.milestone.as_deref();
            milestones.iter().any(|on| Some(on.title.as_str()) == title)
        };
        let issues = self.snapshot.issues.iter().filter(|issue| !shown(issue));
        let rows = in_order(issues.collect()).into_iter();
        rows.map(|issue| (issue, self.issue(issue)))
            .filter(|(issue, row)| row.status != Status::Skipped || !issue.has_label(IDEA))
            .map(|(_, row)| row)
            .collect()
    }

    // --- History ---

    /// What happened to the milestone in the rounds the owner did not throw away.
    fn history(&self, title: &str) -> Vec<Moment> {
        let rounds = self.scene.kept.rounds.iter();
        let (mut rounds, discarded): (Vec<&Round>, Vec<&Round>) = rounds
            .filter(|round| round.milestone == title)
            .partition(|round| round.discarded_at.is_none());
        rounds.sort_by_key(|round| round.created_at);
        let Some(first) = rounds.first() else {
            return Vec::new();
        };
        // Of a run before the first round, or for one that is gone, nothing is in a branch.
        let gone = discarded.iter().filter_map(|round| round.discarded_at);
        let begin = gone.max().map_or(0, |at| at + 1).max(first.created_at);
        let counts = |step: &&StepRecord| step.started_at >= begin;

        let moment = |at, kind, issue| Moment {
            at,
            kind,
            issue,
            size: None,
        };
        let mut history = Vec::new();
        let mut numbers: BTreeMap<u64, bool> = BTreeMap::new();
        for round in &rounds {
            history.push(moment(round.created_at, MomentKind::Started, None));
            for (issue, pr) in self.landings(round) {
                numbers.insert(issue, false);
                history.extend(pr.merged_at.map(|at| Moment {
                    size: Some((pr.additions, pr.deletions)),
                    ..moment(at, MomentKind::Landed, Some(issue))
                }));
            }
            numbers.extend(round.pr.map(|pr| (pr, true)));
        }
        let entry = Entry::Milestone(title.to_owned());
        for issue in self.issues_in(title) {
            if self.scene.kept.entry_of(issue) == entry {
                numbers.entry(issue.number).or_insert(false);
            }
        }
        for (number, own) in numbers {
            let steps: Vec<&StepRecord> = self.steps(number).iter().filter(counts).collect();
            let runs = self.running(number).is_some();
            for (at, kind) in moments(&steps, own, runs) {
                // The PR is ready, not the work on it.
                let issue = (kind != MomentKind::Ready).then_some(number);
                history.push(moment(at, kind, issue));
            }
        }
        for round in &rounds {
            let merged = round.merged_at;
            history.extend(merged.map(|at| moment(at, MomentKind::Merged, None)));
        }
        // Stable: what happened in the same second stays in this order.
        history.sort_by_key(|moment| moment.at);
        let old = history.len().saturating_sub(HISTORY);
        history.split_off(old)
    }
}

/// When an issue, or a round's `own` work, began to run and how each of its runs ended, from its
/// steps. `runs`: it does now.
fn moments(steps: &[&StepRecord], own: bool, runs: bool) -> Vec<(u64, MomentKind)> {
    let mut moments = Vec::new();
    let mut begins = true;
    for (index, step) in steps.iter().enumerate() {
        if begins || matches!(step.step, Step::Implement | Step::Finish) {
            moments.push((step.started_at, MomentKind::Started));
        }
        let ended = match step.outcome {
            Some(Outcome::Stopped) => Some(MomentKind::Asked),
            Some(Outcome::Failed) => Some(MomentKind::Failed),
            Some(Outcome::Killed) => Some(MomentKind::Stopped),
            _ => None,
        };
        begins = ended.is_some();
        // CI passed, unless a session or a failure on the same PR follows: then it conflicted.
        let passed = step.step == Step::Ci
            && step.outcome == Some(Outcome::Done)
            && step.session_id.is_none()
            && match steps.get(index + 1) {
                Some(next) => next.step != Step::Ci || is_passed(next),
                None => !runs,
            };
        let kind = ended.or((own && passed).then_some(MomentKind::Ready));
        moments.extend(step.ended_at.zip(kind));
    }
    moments
}

fn is_passed(step: &StepRecord) -> bool {
    step.outcome == Some(Outcome::Done) && step.session_id.is_none()
}

fn number(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// The issue's newest merged PR.
fn landed_pr(issue: &Issue) -> Option<&PullRequest> {
    let mut prs = issue.pull_requests.iter().rev();
    prs.find(|pr| pr.state == PrState::Merged)
}

/// Whether nothing but the assignee keeps the driver off the issue for good.
fn can_be_taken(issue: &Issue, scene: &Scene) -> bool {
    use Held::{Idea, NeedsDesign, NotByOwner, Outline, Pr};
    let held = held_when_free(issue, scene);
    !matches!(
        held,
        Some(NotByOwner(_) | Idea | NeedsDesign | Outline | Pr(_))
    )
}

/// What would hold the issue if nobody were assigned.
fn held_when_free(issue: &Issue, scene: &Scene) -> Option<Held> {
    let free = Issue {
        assignees: Vec::new(),
        ..issue.clone()
    };
    picker::held(&free, scene)
}

/// The issues in the order they are taken: one that blocks the most first, then the lowest
/// number, and each after those of them that block it. What landed is last, the oldest first.
fn in_order(issues: Vec<&Issue>) -> Vec<&Issue> {
    let (mut landed, mut left): (Vec<&Issue>, Vec<&Issue>) =
        issues.into_iter().partition(|issue| issue.landed);
    left.sort_by_key(|issue| (Reverse(picker::open_blocked_count(issue)), issue.number));
    let mut order: Vec<&Issue> = Vec::new();
    let mut waiting: BTreeSet<u64> = left.iter().map(|issue| issue.number).collect();
    while !left.is_empty() {
        let free = |issue: &&Issue| {
            let mut blockers = issue.blocked_by.iter().filter(|blocker| blocker.open);
            !blockers.any(|blocker| waiting.contains(&blocker.number))
        };
        // Issues that block each other never start: they stay in the order they have.
        let next = left.iter().position(free).unwrap_or(0);
        let issue = left.remove(next);
        waiting.remove(&issue.number);
        order.push(issue);
    }
    landed.sort_by_key(|issue| (landed_pr(issue).and_then(|pr| pr.merged_at), issue.number));
    order.append(&mut landed);
    order
}

/// The threads nobody resolved, whoever began them, and what others than the owner said. Sessions
/// post as the owner: their mark on somebody else's text does not make it theirs.
fn findings(pr: &PullRequest, owner: &str) -> Vec<Finding> {
    let finding = |said: &Remark| {
        let others = !said.author.eq_ignore_ascii_case(owner);
        (others || said.path.is_some()).then(|| Finding {
            path: said.path.clone(),
            by: others.then(|| said.author.clone()),
            text: said.text.clone(),
            url: said.url.clone(),
        })
    };
    pr.findings.iter().filter_map(finding).collect()
}

/// That others said something on the issue itself. It counts like a comment on its PR, but what
/// they said is not read.
fn said_on(issue: &Issue, owner: &str) -> impl Iterator<Item = Finding> {
    let others = picker::others(&issue.comment_authors, owner).into_iter();
    others.map(|login| Finding {
        path: None,
        by: Some(login.to_owned()),
        text: "Wrote something on the issue.".to_owned(),
        url: issue.url.clone(),
    })
}

fn changed_view(changed: Changed) -> ChangedChecks {
    let files = changed.files.into_iter().map(|file| ChangedFile {
        path: file.path,
        what: file.what,
    });
    ChangedChecks {
        issue: changed.issue,
        commits: changed.commits,
        files: files.collect(),
        more: number(changed.more),
    }
}

fn pr_view(pr: &PullRequest, owner: &str) -> Pr {
    let facts = landing::pr_facts(&pr.body);
    Pr {
        number: pr.number,
        url: pr.url.clone(),
        head: pr.head_commit.clone(),
        into: pr.base_branch.clone(),
        draft: pr.draft,
        checks: match pr.ci {
            CiStatus::None => Checks::None,
            CiStatus::Pending => Checks::Running,
            CiStatus::Success => Checks::Passed,
            CiStatus::Failure => Checks::Failed,
        },
        conflicts: pr.merge_state == MergeState::Dirty,
        files: pr.changed_files,
        added: pr.additions,
        removed: pr.deletions,
        open_threads: pr.unresolved_threads,
        resolved_threads: pr.resolved_threads,
        findings: findings(pr, owner),
        before_merging: landing::before_merging(pr, &[]),
        summary: facts.summary,
        decided: facts.decided,
        changed_checks: Vec::new(),
        try_it: facts.try_it,
    }
}

/// The steps of an issue, or of a round's own work, whose PR is `pr`.
fn step_views(
    steps: &[StepRecord],
    running: Option<&Running>,
    pr: Option<&PullRequest>,
) -> Vec<StepView> {
    let last = steps.last().map(|step| step.id);
    let view = |step: &StepRecord| {
        let now = running.filter(|_| Some(step.id) == last && step.outcome.is_none());
        let name = || transcript::name(step.step, step.attempt);
        let file = match (now, &step.session_id, step.outcome) {
            // Its session's id is in the run log only once the session ended.
            (Some(running), _, _) => running.transcript.clone(),
            (None, Some(_), _) => Some(name()),
            // Without a session a CI step only waited.
            (None, None, _) if step.step == Step::Ci => None,
            // It ran, if only for a while, unless it could not begin.
            (None, None, outcome) if step.step == Step::Gate => step
                .gate
                .as_ref()
                .filter(|gate| gate.took.is_some() || outcome != Some(Outcome::Failed))
                .map(|_| transcript::gate_log(step.attempt)),
            // A restart cut it off before its session's id was known.
            (None, None, None) => Some(name()),
            // It failed before its session: what the worktree's preparation wrote may say why.
            (None, None, Some(Outcome::Failed)) => Some(transcript::SETUP.to_owned()),
            (None, None, Some(_)) => None,
        };
        StepView {
            step: step.step,
            attempt: step.attempt,
            started_at: step.started_at,
            ended_at: step.ended_at,
            outcome: step.outcome.map(|outcome| match outcome {
                Outcome::Done => StepOutcome::Done,
                Outcome::Stopped => StepOutcome::Stopped,
                Outcome::Failed => StepOutcome::Failed,
                Outcome::Killed => StepOutcome::Killed,
            }),
            note: match (now, &file) {
                (None, None) => Some(without_session(step, Some(step.id) == last, pr)),
                _ => None,
            },
            transcript: file,
        }
    };
    steps.iter().map(view).collect()
}

/// What happened in a step that has no session to show. The run log does not keep what the
/// checks said, and the PR only says what they say now, which is about the `last` step.
fn without_session(step: &StepRecord, last: bool, pr: Option<&PullRequest>) -> String {
    let ci = pr.filter(|_| last).map(|pr| pr.ci);
    let text = match (step.step, step.outcome, ci) {
        (Step::Ci, None, _) => "It was cut off while it waited for its checks.",
        (Step::Ci, Some(Outcome::Killed), _) => "It was stopped before its checks were through.",
        (Step::Ci, Some(Outcome::Done), Some(CiStatus::Success)) => {
            "No session was needed: the checks on GitHub passed."
        }
        (Step::Ci, Some(Outcome::Done), Some(CiStatus::None)) => {
            "No checks ran on this pull request."
        }
        (Step::Ci, Some(Outcome::Done), Some(CiStatus::Pending)) => {
            "No session was needed. The checks on GitHub run again."
        }
        (Step::Ci, _, Some(CiStatus::Failure)) => "The checks on GitHub are red.",
        // Its branch was brought up to date, or there was more to do on it.
        (Step::Ci, Some(Outcome::Done), _) if !last => {
            "No session was needed here. The work went on in the next step."
        }
        (Step::Ci, Some(Outcome::Done), _) => "No session was needed.",
        (Step::Gate, None | Some(Outcome::Killed), _) => "It ended before the gate ran.",
        (Step::Gate, _, _) => "The gate did not run.",
        _ => "No session ran in this step.",
    };
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::changes::{ChangeKind, Commit, FileChange};
    use crate::github::fake::{green_pr, issue, level, snapshot};
    use crate::github::{self, Relation};
    use crate::model::{Before, Decision};
    use crate::picker::{Choice, LastSteps, can_run, choose};
    use crate::state::{
        Found, Kept, Read, ReadError, STOPPED_WITH_QUESTION, Said, Steps, Switch, Talk, apply_read,
    };
    use crate::store::GateRun;

    const OWNER: &str = "owner";
    const TITLE: &str = "M1: Physics";
    const ROUND: &str = "milestone/m1-physics";
    /// The PR of the round.
    const PR: u64 = 50;
    /// Long after everything here happened.
    const NOW: u64 = 10_000;

    fn the_milestone() -> Entry {
        Entry::Milestone(TITLE.to_owned())
    }

    fn open(number: u64) -> Relation {
        Relation { number, open: true }
    }

    fn with(number: u64, change: impl FnOnce(&mut Issue)) -> Issue {
        let mut issue = issue(number, OWNER);
        issue.milestone = Some(TITLE.to_owned());
        change(&mut issue);
        issue
    }

    fn plain_issue(number: u64) -> Issue {
        with(number, |_| {})
    }

    fn labelled(number: u64, label: &str) -> Issue {
        with(number, |issue| issue.labels = vec![label.to_owned()])
    }

    fn mine(number: u64) -> Issue {
        with(number, |issue| issue.assignees = vec!["Owner".to_owned()])
    }

    /// A project as the driver has it, before a read of GitHub goes in.
    #[derive(Clone)]
    struct World {
        state: DriverState,
        read: Snapshot,
        steps: Steps,
        left_at: Option<u64>,
    }

    /// `M1: Physics` with these issues. It is on, and its round began at 100.
    fn world(issues: Vec<Issue>) -> World {
        let mut read = snapshot(issues, Vec::new());
        read.at = 9_000;
        read.milestones.push(github::Milestone {
            number: 1,
            title: TITLE.to_owned(),
            url: "https://github.com/o/r/milestone/1".to_owned(),
            open_issues: number(read.issues.len()),
            closed_issues: 0,
            due: None,
        });
        read.branches.insert(ROUND.to_owned(), level("r0"));
        World {
            state: DriverState {
                kept: Kept {
                    run_state: RunState::Running,
                    entries: vec![Switch {
                        entry: the_milestone(),
                        on: true,
                    }],
                    rounds: vec![Round::new(TITLE, ROUND, 100)],
                    ..Kept::default()
                },
                ..DriverState::default()
            },
            read,
            steps: Steps::new(),
            left_at: None,
        }
    }

    /// The milestone was never switched on.
    fn untouched(issues: Vec<Issue>) -> World {
        let mut world = world(issues);
        world.state.kept = Kept::default();
        world.read.branches.clear();
        world
    }

    impl World {
        fn change(mut self, change: impl FnOnce(&mut Self)) -> Self {
            change(&mut self);
            self
        }

        fn kept(self, change: impl FnOnce(&mut Kept)) -> Self {
            self.change(|world| change(&mut world.state.kept))
        }

        fn off(self) -> Self {
            self.kept(|kept| kept.entries[0].on = false)
        }

        fn paused(self) -> Self {
            self.kept(|kept| kept.run_state = RunState::Paused)
        }

        fn alone(self, issue: u64, on: bool) -> Self {
            let entry = Entry::Issue(issue);
            self.kept(|kept| kept.entries.push(Switch { entry, on }))
        }

        /// A step of the issue, or of the round's PR, with a session. Each began 10 seconds
        /// after the one before it and took 5.
        fn ran(self, issue: u64, step: Step, outcome: Option<Outcome>) -> Self {
            self.step(issue, step, outcome, |_| {})
        }

        /// CI passed without a session.
        fn passed(self, issue: u64) -> Self {
            let done = Some(Outcome::Done);
            self.step(issue, Step::Ci, done, |step| step.session_id = None)
        }

        fn step(
            mut self,
            issue: u64,
            step: Step,
            outcome: Option<Outcome>,
            change: impl FnOnce(&mut StepRecord),
        ) -> Self {
            let id = self.steps.values().map(Vec::len).sum::<usize>() as i64 + 1;
            let at = 200 + 10 * id.unsigned_abs();
            let branch = match issue {
                PR => ROUND.to_owned(),
                _ => format!("issue/{issue}"),
            };
            let steps = self.steps.entry(issue).or_default();
            let before = steps.iter().filter(|other| other.step == step).count();
            let mut record = StepRecord {
                id,
                issue,
                step,
                attempt: number(before) + 1,
                session_id: Some(format!("s-{id}")),
                worktree: Some(PathBuf::from(format!("C:/r.worktrees/{issue}"))),
                branch: Some(branch),
                started_at: at,
                ended_at: outcome.map(|_| at + 5),
                outcome,
                talked_to: None,
                gate: None,
            };
            change(&mut record);
            steps.push(record);
            self
        }

        /// The issue's PR into the round, with the issue's number plus 100.
        fn pr(mut self, issue: u64, change: impl FnOnce(&mut PullRequest)) -> Self {
            let mut pr = PullRequest {
                head_branch: format!("issue/{issue}"),
                base_branch: ROUND.to_owned(),
                body: format!("Closes #{issue}"),
                ..green_pr(issue + 100)
            };
            change(&mut pr);
            self.read.prs.push(pr);
            self
        }

        /// The issue is through and in the round, since `at`.
        fn landed(self, issue: u64, at: u64) -> Self {
            self.passed(issue).pr(issue, |pr| {
                pr.state = PrState::Merged;
                pr.merged_at = Some(at);
            })
        }

        /// The round's own PR.
        fn round_pr(mut self, change: impl FnOnce(&mut PullRequest)) -> Self {
            let mut pr = PullRequest {
                head_branch: ROUND.to_owned(),
                head_commit: "r0".to_owned(),
                ..green_pr(PR)
            };
            change(&mut pr);
            self.read.prs.push(pr);
            self.read.branches.get_mut(ROUND).unwrap().ahead = 1;
            self.kept(|kept| kept.rounds[0].pr = Some(PR))
        }

        /// The own work is through: the PR waits for the owner's merge since 9500.
        fn finished(self) -> Self {
            let world = self
                .round_pr(|_| {})
                .ran(PR, Step::Finish, Some(Outcome::Done));
            let world = world.step(PR, Step::Ci, Some(Outcome::Done), |step| {
                step.session_id = None;
                step.ended_at = Some(9_500);
            });
            world.kept(|kept| kept.rounds[0].finished_head = Some("r0".to_owned()))
        }

        fn item(self, issue: u64, kind: ItemKind, reason: &str) -> Self {
            let item = Item {
                issue,
                title: format!("M1.1: Issue {issue}"),
                kind,
                reason: reason.to_owned(),
                question: (kind == ItemKind::Question).then(|| "Red or blue?".to_owned()),
                since: 5_000 + issue,
            };
            self.kept(|kept| kept.items.push(item))
        }

        fn running(self, issue: u64, step: Step, transcript: Option<&str>) -> Self {
            let running = Running {
                issue,
                title: match issue {
                    PR => TITLE.to_owned(),
                    _ => format!("Issue {issue}"),
                },
                entry: the_milestone(),
                own: issue == PR,
                step,
                since: 8_000,
                transcript: transcript.map(str::to_owned),
                now: Some("Edit a.rs".to_owned()),
            };
            self.change(|world| world.state.running.push(running))
        }

        fn talk(self, issue: u64, terminal: bool) -> Self {
            let talk = Talk {
                issue,
                transcript: "implement-1.jsonl".to_owned(),
                since: 7_000,
                terminal,
            };
            self.change(|world| world.state.talks.push(talk))
        }

        /// The driver's state after it read all this from GitHub.
        fn state(&self) -> DriverState {
            let mut state = self.state.clone();
            let rounds = state.kept.rounds.iter();
            let found = Found {
                snapshot: self.read.clone(),
                asked: rounds.map(|round| round.branch.clone()).collect(),
                steps: Arc::new(self.steps.clone()),
                commits: Arc::clone(&self.state.commits),
            };
            let read = Read {
                result: Ok(found),
                epoch: 0,
            };
            apply_read(&mut state, read, NOW);
            state
        }

        fn about(&self) -> About<'static> {
            About {
                repo: "O/R",
                owner: OWNER,
                left_at: self.left_at,
            }
        }

        fn project(&self) -> Project {
            project(&self.state(), &self.about())
        }

        fn turns(&self) -> Vec<Turn> {
            turns(&self.state(), &self.project())
        }

        /// The only milestone.
        fn milestone(&self) -> Milestone {
            let mut milestones = self.project().milestones;
            assert_eq!(milestones.len(), 1);
            milestones.remove(0)
        }

        fn own(&self) -> IssueRow {
            self.milestone().own.unwrap()
        }

        fn row(&self, number: u64) -> IssueRow {
            let project = self.project();
            let of_milestones = project.milestones.into_iter().flat_map(|on| on.issues);
            let mut rows = of_milestones.chain(project.loose);
            rows.find(|row| row.number == number).unwrap()
        }

        /// The status of an issue and why it has it.
        fn why(&self, number: u64) -> (Status, String) {
            says(&self.row(number))
        }

        fn actions(&self, number: u64) -> Vec<Action> {
            self.row(number).actions
        }
    }

    fn says(row: &IssueRow) -> (Status, String) {
        (row.status, row.reason.clone().unwrap_or_default())
    }

    fn is(status: Status, reason: &str) -> (Status, String) {
        (status, reason.to_owned())
    }

    /// What a session that ended leaves to do.
    const SESSION: [Action; 3] = [Action::Ask, Action::OpenTerminal, Action::OpenWorktree];

    fn and_session(actions: &[Action]) -> Vec<Action> {
        actions.iter().chain(&SESSION).copied().collect()
    }

    // The issues' statuses, each with its reason and what the owner can do.

    #[test]
    fn an_issue_that_is_ready_is_next_while_its_milestone_is_on() {
        let on = world(vec![plain_issue(1)]);
        assert_eq!(on.why(1), is(Status::Next, ""));
        assert_eq!(on.actions(1), []);
        let off = on.off();
        assert_eq!(off.why(1), is(Status::Idle, ""));
        assert_eq!(off.actions(1), [Action::Run]);
        let new = untouched(vec![plain_issue(1)]);
        assert_eq!(new.why(1), is(Status::Idle, ""));
        assert_eq!(new.actions(1), [Action::Run]);
    }

    #[test]
    fn nothing_can_run_where_the_owner_cannot_write() {
        let world = untouched(vec![plain_issue(1)]).change(|it| it.read.repo.can_push = false);
        assert_eq!(world.actions(1), []);
        let milestone = world.milestone();
        assert_eq!(
            milestone.refused.as_deref(),
            Some("You cannot write to o/r")
        );
        assert_eq!((milestone.can_run, milestone.actions), (0, vec![]));
        let problems = world.project().problems;
        assert_eq!(problems[0].kind, ProblemKind::NoAccess);
        assert_eq!(
            problems[0].text,
            "You cannot write to o/r, so nothing can run."
        );
    }

    #[test]
    fn an_issue_waits_for_what_the_driver_waits_for() {
        let area = |number| labelled(number, "area/physics");
        let blocked = with(3, |issue| issue.blocked_by = vec![open(1), open(2)]);
        let world = world(vec![area(1), area(2), blocked]).running(1, Step::Implement, None);
        assert_eq!(world.why(2), is(Status::Waiting, "Waits for #1, same area"));
        assert_eq!(world.why(3), is(Status::Waiting, "Waits for #1, #2"));
        // While nothing is on, only what does not pass by itself says so.
        let off = world.off();
        assert_eq!(off.why(2), is(Status::Idle, ""));
        assert_eq!(off.why(3), is(Status::Idle, "Waits for #1, #2"));
    }

    #[test]
    fn an_issue_names_the_blocker_in_another_repository() {
        let blocked = with(3, |issue| {
            issue.blocked_elsewhere = vec!["other/repo#1".to_owned()];
        });
        let world = world(vec![plain_issue(1), blocked]);
        let waits = is(Status::Waiting, "Waits for other/repo#1");
        assert_eq!(world.why(3), waits);
        assert_eq!(world.why(1), is(Status::Next, ""));
    }

    #[test]
    fn an_issue_says_when_it_waits_for_what_is_not_switched_on() {
        let loose = |number, blockers: &[u64]| {
            with(number, |issue| {
                issue.milestone = None;
                issue.blocked_by = blockers.iter().copied().map(open).collect();
            })
        };
        let issues = vec![plain_issue(1), loose(2, &[]), loose(3, &[1, 2])];
        let world = world(issues).alone(3, true);
        let one = "Waits for #1, and for #2, which is not switched on";
        assert_eq!(world.why(3), is(Status::Waiting, one));
        let both = world.clone().off();
        let neither = "Waits for #1, #2, which are not switched on";
        assert_eq!(both.why(3), is(Status::Waiting, neither));
        let on = world.alone(2, true);
        assert_eq!(on.why(3), is(Status::Waiting, "Waits for #1, #2"));
    }

    /// It would look switched on and never start.
    #[test]
    fn an_issue_can_run_only_once_what_it_waits_for_does() {
        let after_1 = with(2, |issue| {
            issue.milestone = None;
            issue.blocked_by = vec![open(1)];
        });
        let on = world(vec![mine(1), after_1]);
        assert_eq!(on.why(2), is(Status::Idle, "Waits for #1"));
        assert_eq!(on.actions(2), [Action::Run]);
        let off = on.clone().off();
        let reason = "Waits for #1, which is not switched on";
        assert_eq!(off.why(2), is(Status::Idle, reason));
        assert_eq!(off.actions(2), []);
        // In its round's branch already, it only waits for the merge.
        let landed = off.landed(1, 700);
        assert_eq!(landed.why(2), is(Status::Idle, "Waits for #1"));
        assert_eq!(landed.actions(2), [Action::Run]);
    }

    #[test]
    fn an_issue_that_only_the_owner_can_free_is_left_out() {
        let outline = with(4, |issue| issue.body = "Outline · later".to_owned());
        let theirs = with(5, |issue| issue.author = Some("alice".to_owned()));
        let elsewhere = with(6, |issue| issue.assignees = vec!["alice".to_owned()]);
        let world = world(vec![
            mine(1),
            labelled(2, "idea"),
            plain_issue(3),
            outline,
            theirs,
            elsewhere,
        ])
        .pr(3, |_| {});
        for (number, reason, action) in [
            (1, "Assigned to you", Some(Action::Take)),
            (2, "Only an idea so far", None),
            (3, "Has PR #103 already", None),
            (4, "Not written out yet", None),
            (5, "Written by someone else", None),
            (6, "Assigned to alice", None),
        ] {
            assert_eq!(world.why(number), is(Status::Skipped, reason));
            let action: Vec<Action> = action.into_iter().collect();
            assert_eq!(world.actions(number), action, "#{number}");
            assert_eq!(world.clone().off().why(number).0, Status::Skipped);
        }
    }

    #[test]
    fn an_issue_of_the_owners_can_be_handed_over_only_when_it_could_run_then() {
        let outline = with(1, |issue| {
            issue.assignees = vec![OWNER.to_owned()];
            issue.body = "Outline · later".to_owned();
        });
        let both = with(2, |issue| {
            issue.assignees = vec![OWNER.to_owned(), "alice".to_owned()];
        });
        let with_pr = world(vec![outline, both, mine(3)]);
        let with_pr = with_pr.pr(3, |pr| pr.base_branch = "main".to_owned());
        for (number, reason) in [
            (1, "Assigned to you, and not written out yet"),
            (2, "Assigned to you, alice"),
            (3, "You work on it in #103"),
        ] {
            assert_eq!(with_pr.why(number), is(Status::Skipped, reason));
            assert_eq!(with_pr.actions(number), [], "so it says why");
        }
    }

    #[test]
    fn an_issue_that_needs_a_decision_takes_one_before_it_ever_ran() {
        let new = world(vec![labelled(1, NEEDS_DESIGN)]);
        assert_eq!(new.why(1), is(Status::Decision, ""));
        assert_eq!(new.actions(1), [Action::Decide]);
        assert_eq!(new.turns(), []);
        // Its question was taken off the list: the session is still there.
        let ran = new.ran(1, Step::Implement, Some(Outcome::Stopped));
        assert_eq!(ran.why(1), is(Status::Decision, ""));
        assert_eq!(ran.actions(1), and_session(&[Action::Continue]));
    }

    #[test]
    fn a_running_issue_shows_its_step_and_takes_words_while_a_session_runs() {
        let world = |step, transcript| {
            world(vec![mine(1)])
                .ran(1, step, None)
                .running(1, step, transcript)
        };
        let row = world(Step::Implement, Some("implement-1.jsonl")).row(1);
        assert_eq!(says(&row), is(Status::Working, ""));
        assert_eq!((row.step, row.since), (Some(Step::Implement), Some(8_000)));
        let tell = [Action::Tell, Action::Stop, Action::OpenWorktree];
        assert_eq!(row.actions, tell);
        for (step, transcript) in [
            (Step::Ci, None),
            (Step::Implement, Some(transcript::SETUP)),
            (Step::Gate, Some("gate-1.log")),
        ] {
            let stop = [Action::Stop, Action::OpenWorktree];
            assert_eq!(world(step, transcript).actions(1), stop, "{step:?}");
        }
    }

    #[test]
    fn a_question_waits_for_the_owner() {
        let asking = with(1, |issue| issue.labels = vec![NEEDS_DESIGN.to_owned()]);
        let world = world(vec![asking])
            .ran(1, Step::Implement, Some(Outcome::Stopped))
            .item(1, ItemKind::Question, STOPPED_WITH_QUESTION);
        let row = world.row(1);
        assert_eq!(says(&row), is(Status::Question, ""));
        assert_eq!(row.question.as_deref(), Some("Red or blue?"));
        assert_eq!(row.since, Some(5_001));
        assert_eq!(
            row.actions,
            and_session(&[Action::Continue, Action::Dismiss])
        );
    }

    #[test]
    fn a_failure_says_why_until_it_is_dismissed() {
        let failed = world(vec![mine(1)]).ran(1, Step::Review, Some(Outcome::Failed));
        let listed = failed
            .clone()
            .item(1, ItemKind::Failed, "Its review failed");
        assert_eq!(listed.why(1), is(Status::Failed, "Its review failed"));
        let actions = and_session(&[Action::Continue, Action::Dismiss]);
        assert_eq!(listed.actions(1), actions);
        // Off the list it is still failed, and no turn.
        assert_eq!(failed.why(1), is(Status::Failed, "Its last step failed"));
        assert_eq!(failed.actions(1), and_session(&[Action::Continue]));
        assert_eq!(failed.turns(), []);
    }

    #[test]
    fn an_issue_the_owner_stopped_is_no_turn() {
        let stopped = world(vec![mine(1)]).ran(1, Step::Implement, Some(Outcome::Killed));
        let listed = stopped.clone().item(1, ItemKind::Stopped, STOPPED_BY_OWNER);
        for world in [stopped, listed] {
            assert_eq!(world.why(1), is(Status::Stopped, "Stopped by you"));
            assert_eq!(world.actions(1), and_session(&[Action::Continue]));
            assert_eq!(world.turns(), []);
        }
    }

    #[test]
    fn what_only_the_owner_can_let_land_waits_for_a_look() {
        let open = |change: fn(&mut PullRequest)| world(vec![mine(1)]).passed(1).pr(1, change);
        let reason = "The review left 2 findings open";
        let threads = open(|pr| pr.unresolved_threads = 2);
        let listed = threads.clone().item(1, ItemKind::Look, reason);
        for world in [threads.clone(), listed] {
            assert_eq!(world.why(1), is(Status::Look, reason));
            assert_eq!(
                world.actions(1)[..2],
                [Action::Continue, Action::LandAnyway]
            );
        }
        assert_eq!(threads.turns(), [], "the driver lists it in a moment");
        // A draft does not land whatever the owner says.
        let draft = open(|pr| pr.draft = true);
        assert_eq!(draft.why(1), is(Status::Look, "Its PR is a draft"));
        assert!(!draft.actions(1).contains(&Action::LandAnyway));
    }

    #[test]
    fn a_pr_that_is_through_goes_into_the_branch_next() {
        let through = || world(vec![mine(1)]).passed(1).pr(1, |_| {});
        let next = is(Status::Next, "Goes into the milestone's branch next");
        assert_eq!(through().why(1), next);
        // What stands in the way of it is the driver's to clear.
        for change in [
            (|pr| pr.ci = CiStatus::Pending) as fn(&mut PullRequest),
            |pr| pr.merge_state = MergeState::Dirty,
            |pr| pr.behind = Some(3),
            |pr| pr.base_branch = "main".to_owned(),
        ] {
            assert_eq!(world(vec![mine(1)]).passed(1).pr(1, change).why(1), next);
        }
        let off = through().off();
        let later = "Goes into the milestone's branch once that runs";
        assert_eq!(off.why(1), is(Status::Idle, later));
        let approved = off.kept(|kept| {
            kept.approved.insert(101, word(0));
        });
        assert_eq!(approved.why(1), next, "the owner said so");
    }

    /// The owner's word for a PR of [`green_pr`] with so many open threads.
    fn word(threads: u32) -> Approval {
        Approval {
            head: "abc123".to_owned(),
            said: Said { others: 0, threads },
        }
    }

    #[test]
    fn a_pr_of_two_issues_waits_for_both() {
        let world = world(vec![mine(1), mine(2)])
            .passed(1)
            .step(2, Step::Review, Some(Outcome::Failed), |step| {
                step.branch = Some("issue/1".to_owned());
            })
            .pr(1, |pr| pr.body = "Closes #1, closes #2".to_owned());
        assert_eq!(world.why(1), is(Status::Waiting, "Waits for #2, same PR"));
        assert_eq!(world.why(2).0, Status::Failed);
    }

    #[test]
    fn what_landed_is_done() {
        let row = world(vec![mine(1)]).landed(1, 700).row(1);
        assert_eq!(says(&row), is(Status::Landed, ""));
        assert_eq!(row.since, Some(700));
        assert_eq!(row.pr.unwrap().number, 101);
        assert_eq!(row.actions, [], "its worktree is gone");
    }

    #[test]
    fn an_issue_the_owner_let_go_on_waits_for_a_place() {
        let back = world(vec![
            plain_issue(1),
            labelled(2, "area/a"),
            labelled(3, "area/a"),
        ])
        .ran(1, Step::Review, Some(Outcome::Failed))
        .pr(1, |_| {});
        assert_eq!(
            back.why(1),
            is(Status::Next, "Goes on when a place is free")
        );
        assert_eq!(back.actions(1), SESSION);
        let off = back.off();
        assert_eq!(off.why(1), is(Status::Idle, ""));
        assert_eq!(off.actions(1), and_session(&[Action::Continue]));
        let busy = world(vec![labelled(2, "area/a"), labelled(3, "area/a")])
            .running(2, Step::Implement, None)
            .ran(3, Step::Review, Some(Outcome::Killed))
            .pr(3, |_| {});
        assert_eq!(busy.why(3), is(Status::Waiting, "Waits for #2, same area"));
    }

    #[test]
    fn an_interrupted_issue_goes_on_by_itself_or_at_resume() {
        let cut = world(vec![mine(1)])
            .ran(1, Step::Implement, None)
            .change(|world| world.state.to_resume = vec![1]);
        assert_eq!(cut.why(1), is(Status::Next, "Goes on where it was"));
        let paused = cut.paused();
        assert_eq!(paused.why(1), is(Status::Next, "Goes on when you resume"));
        // Its session takes no words meanwhile.
        assert_eq!(paused.actions(1), [Action::OpenWorktree]);
    }

    #[test]
    fn nothing_says_it_goes_on_by_itself_in_a_paused_project() {
        let changes = |kept: &mut Kept| kept.rounds[0].changes_asked = true;
        let through = || world(vec![mine(1)]).passed(1);
        let accepted = through().pr(1, |pr| pr.unresolved_threads = 2);
        let accepted = accepted.kept(|kept| {
            kept.approved.insert(101, word(2));
        });
        let worlds = [
            // The owner answered it, or had it continue.
            world(vec![plain_issue(1)])
                .ran(1, Step::Review, Some(Outcome::Failed))
                .pr(1, |_| {}),
            through().pr(1, |_| {}),
            accepted,
        ];
        let at_resume = is(Status::Next, "Goes on when you resume");
        for world in worlds {
            assert_eq!(world.why(1).0, Status::Next);
            assert_ne!(world.why(1), at_resume);
            assert_eq!(world.paused().why(1), at_resume);
        }
        let own = world(vec![mine(1)]).landed(1, 700).finished();
        let own = own.kept(changes).paused().own();
        assert_eq!(says(&own), at_resume);
        let new = world(vec![plain_issue(1)]).paused();
        assert_eq!(new.why(1), is(Status::Next, "Starts when you resume"));
    }

    #[test]
    fn while_a_project_pauses_only_what_was_cut_off_still_goes_on() {
        let pausing = world(vec![mine(1), plain_issue(2)])
            .ran(1, Step::Implement, None)
            .change(|world| world.state.to_resume = vec![1])
            .kept(|kept| kept.run_state = RunState::Pausing);
        assert_eq!(pausing.why(1), is(Status::Next, "Goes on where it was"));
        assert_eq!(pausing.why(2), is(Status::Next, "Starts when you resume"));
    }

    #[test]
    fn an_issue_by_itself_ends_with_a_pr_the_owner_merges() {
        let alone = world(vec![mine(1)]).off().alone(1, true).passed(1);
        let ready = alone.clone().pr(1, |pr| pr.base_branch = "main".to_owned());
        let row = ready.row(1);
        assert_eq!(says(&row), is(Status::Ready, ""));
        assert_eq!(row.since, Some(215));
        assert_eq!(
            row.actions[..2],
            [Action::Merge, Action::RequestChanges],
            "{:?}",
            row.actions
        );
        // An old look at its findings is settled by that.
        let looked = ready.item(1, ItemKind::Look, "The review left one finding open");
        assert_eq!(looked.why(1).0, Status::Ready);
        let draft = alone.pr(1, |pr| {
            pr.base_branch = "main".to_owned();
            pr.draft = true;
        });
        assert_ne!(draft.why(1).0, Status::Ready);
    }

    #[test]
    fn an_issue_switched_on_by_itself_can_go_off_before_it_runs() {
        let loose = with(1, |issue| issue.milestone = None);
        let queued = world(vec![loose]).alone(1, true);
        assert_eq!(queued.why(1), is(Status::Next, ""));
        assert_eq!(queued.actions(1), [Action::Stop]);
    }

    #[test]
    fn while_the_owner_talks_to_a_session_only_that_is_possible() {
        let failed = world(vec![mine(1)])
            .ran(1, Step::Review, Some(Outcome::Failed))
            .item(1, ItemKind::Failed, "Its review failed");
        let answers = failed.clone().talk(1, false);
        let row = answers.row(1);
        assert_eq!(row.status, Status::Failed);
        let answering = [Action::Ask, Action::Stop, Action::OpenWorktree];
        assert_eq!(row.actions, answering);
        assert!(!row.talk.unwrap().terminal);
        let terminal = failed.talk(1, true);
        assert_eq!(terminal.actions(1), [Action::OpenWorktree]);
        // The talk is no reason to wait for.
        let next = world(vec![plain_issue(1)])
            .ran(1, Step::Implement, Some(Outcome::Killed))
            .talk(1, false);
        assert_eq!(next.why(1), is(Status::Next, ""));
    }

    #[test]
    fn issues_wait_while_the_own_work_changes_the_branch() {
        let world = world(vec![mine(1), plain_issue(2), mine(3)])
            .landed(1, 700)
            .passed(3)
            .pr(3, |_| {})
            .round_pr(|_| {});
        assert_eq!(world.why(2).0, Status::Next);
        let runs = world.clone().running(PR, Step::Finish, None);
        let waits = is(Status::Waiting, "Waits for the milestone's pull request");
        assert_eq!(runs.why(2), waits);
        assert_eq!(runs.why(3), waits);
        // It comes before new issues when the owner asked for changes.
        let asked = world.kept(|kept| kept.rounds[0].changes_asked = true);
        assert_eq!(asked.why(2), waits);
        assert_eq!(asked.why(3).0, Status::Next, "that lands first");
    }

    // The own work.

    #[test]
    fn the_own_work_has_a_row_once_it_began() {
        let done = world(vec![mine(1)]).landed(1, 700);
        assert_eq!(done.milestone().own, None);
        let pr = done.round_pr(|pr| pr.draft = true);
        assert_eq!(pr.milestone().own, None);
        let runs = pr.clone().ran(PR, Step::Finish, None).running(
            PR,
            Step::Finish,
            Some("finish-1.jsonl"),
        );
        let own = runs.own();
        assert_eq!(own.number, PR);
        assert_eq!(says(&own), is(Status::Working, ""));
        assert_eq!(own.step, Some(Step::Finish));
        let actions = [Action::Tell, Action::Stop, Action::OpenWorktree];
        assert_eq!(own.actions, actions);
        let cut = pr
            .ran(PR, Step::Finish, None)
            .change(|world| world.state.to_resume = vec![PR]);
        assert_eq!(says(&cut.own()), is(Status::Next, "Goes on where it was"));
        assert_eq!(cut.milestone().phase, Phase::Finishing);
    }

    #[test]
    fn own_work_that_asks_or_failed_is_the_owners() {
        let ended = |outcome| {
            world(vec![mine(1)])
                .landed(1, 700)
                .round_pr(|pr| pr.labels = vec![NEEDS_DESIGN.to_owned()])
                .ran(PR, Step::Finish, Some(outcome))
        };
        let asked = ended(Outcome::Stopped);
        let listed = asked
            .clone()
            .item(PR, ItemKind::Question, STOPPED_WITH_QUESTION);
        let own = listed.own();
        assert_eq!(own.status, Status::Question);
        assert_eq!(own.question.as_deref(), Some("Red or blue?"));
        let both = and_session(&[Action::Continue, Action::Dismiss]);
        assert_eq!(own.actions, both);
        assert_eq!(listed.milestone().phase, Phase::Finishing);
        let dismissed = asked.own();
        assert_eq!(dismissed.status, Status::Decision);
        assert_eq!(dismissed.actions, and_session(&[Action::Continue]));

        let without_label = |outcome| {
            ended(outcome).change(|world| world.read.prs.last_mut().unwrap().labels.clear())
        };
        let failed = without_label(Outcome::Failed);
        assert_eq!(
            says(&failed.own()),
            is(Status::Failed, "Its last step failed")
        );
        assert_eq!(failed.own().actions, and_session(&[Action::Continue]));
        let listed = failed.item(PR, ItemKind::Failed, "The last session failed: x");
        assert_eq!(listed.own().actions, both);
        let stopped = without_label(Outcome::Killed);
        assert_eq!(says(&stopped.own()), is(Status::Stopped, "Stopped by you"));
        assert_eq!(stopped.own().actions, and_session(&[Action::Continue]));
        // The owner let it go on.
        let back = stopped.kept(|kept| kept.rounds[0].changes_asked = true);
        let goes_on = is(Status::Next, "Goes on when a place is free");
        assert_eq!(says(&back.own()), goes_on);
    }

    #[test]
    fn own_work_begins_again_when_more_landed() {
        let more = || {
            world(vec![mine(1), mine(2)])
                .landed(1, 700)
                .landed(2, 800)
                .finished()
                .kept(|kept| kept.rounds[0].finished_head = Some("before".to_owned()))
        };
        assert_eq!(says(&more().own()), is(Status::Next, ""));
        assert_eq!(more().milestone().phase, Phase::Finishing);
        assert_eq!(more().off().own().status, Status::Idle);
        let first = more().change(|world| world.read.issues.push(plain_issue(3)));
        let waits = is(Status::Waiting, "Waits for the milestone's issues");
        assert_eq!(says(&first.own()), waits);
        assert_eq!(first.milestone().phase, Phase::Working);
    }

    // Milestones.

    #[test]
    fn a_milestone_says_where_it_is() {
        let phase = |world: &World| world.milestone().phase;
        let two = || vec![mine(1), plain_issue(2)];
        let asks = || vec![mine(1), labelled(2, NEEDS_DESIGN)];
        assert_eq!(phase(&untouched(two())), Phase::Off);
        assert_eq!(phase(&world(two())), Phase::Working);
        let runs = world(two()).running(2, Step::Implement, None);
        assert_eq!(phase(&runs), Phase::Working);
        assert_eq!(phase(&runs.off()), Phase::Pausing);
        assert_eq!(phase(&world(two()).off()), Phase::Off);
        // Nothing in it yet, and nothing can run without the owner.
        assert_eq!(phase(&world(asks())), Phase::Working);
        let landed = world(asks()).landed(1, 700);
        assert_eq!(phase(&landed), Phase::Finishing);
        assert_eq!(phase(&landed.clone().off()), Phase::Off);
        assert_eq!(phase(&landed.clone().paused()), Phase::Finishing);
        let own = landed.running(PR, Step::Finish, None).round_pr(|_| {});
        assert_eq!(phase(&own), Phase::Finishing);
    }

    #[test]
    fn a_milestone_is_ready_once_its_own_work_is_through() {
        let ready = world(vec![mine(1), labelled(2, IDEA)])
            .landed(1, 700)
            .finished();
        let milestone = ready.milestone();
        assert_eq!(milestone.phase, Phase::Ready);
        let own = milestone.own.unwrap();
        assert_eq!(says(&own), is(Status::Ready, ""));
        assert_eq!(own.since, Some(9_500));
        let merge = [Action::Merge, Action::RequestChanges];
        assert_eq!(own.actions, and_session(&merge));
        assert_eq!(
            milestone.actions,
            [
                Action::Merge,
                Action::RequestChanges,
                Action::Ask,
                Action::Discard
            ]
        );
        assert_eq!(ready.clone().off().milestone().phase, Phase::Ready);
        assert_eq!(ready.clone().paused().milestone().phase, Phase::Ready);
        // Not once somebody pushed to it, or the owner asked for more.
        let pushed = ready
            .clone()
            .change(|world| world.read.prs.last_mut().unwrap().head_commit = "r1".to_owned());
        assert_ne!(pushed.milestone().phase, Phase::Ready);
        let asked = ready.kept(|kept| kept.rounds[0].changes_asked = true);
        assert_eq!(asked.milestone().phase, Phase::Finishing);
    }

    /// #1 landed, #2 waits for an answer, and the own work is through.
    fn partial() -> World {
        let world = world(vec![mine(1), labelled(2, NEEDS_DESIGN)])
            .landed(1, 700)
            .round_pr(|pr| pr.draft = true)
            .ran(PR, Step::Finish, Some(Outcome::Done))
            .item(PR, ItemKind::Look, "1 of 2 issues are in it");
        world.kept(|kept| kept.rounds[0].finished_head = Some("r0".to_owned()))
    }

    #[test]
    fn a_milestone_with_issues_missing_needs_a_look_and_can_be_taken_as_it_is() {
        // Also where GitHub has no drafts and the PR looks ready.
        let no_drafts = partial().change(|world| world.read.prs.last_mut().unwrap().draft = false);
        for world in [partial(), no_drafts] {
            let milestone = world.milestone();
            assert_eq!(milestone.phase, Phase::Finishing);
            assert_eq!(milestone.actions, [Action::LandAnyway, Action::Pause]);
            let own = milestone.own.unwrap();
            assert_eq!(says(&own), is(Status::Look, "1 of 2 issues are in it"));
            let accept = [Action::LandAnyway, Action::RequestChanges];
            assert_eq!(own.actions, and_session(&accept));
            let turns: Vec<_> = world.turns().iter().map(|turn| turn.kind).collect();
            assert_eq!(turns, [TurnKind::Look]);
        }
        // The counts are those of now.
        let more = partial().change(|world| {
            let joined = labelled(3, NEEDS_DESIGN);
            world.read.issues.push(joined);
        });
        assert_eq!(says(&more.own()).1, "1 of 3 issues are in it");
        // With nothing missing any more its own work goes on by itself.
        let whole = partial().change(|world| world.read.issues.retain(|issue| issue.number != 2));
        assert_eq!(whole.own().status, Status::Next);
        assert_eq!(whole.turns(), []);
        assert!(!whole.milestone().actions.contains(&Action::LandAnyway));
    }

    #[test]
    fn a_ready_pr_can_be_merged_while_more_of_the_milestone_runs() {
        let more = world(vec![mine(1), plain_issue(2)])
            .landed(1, 700)
            .finished();
        for world in [more.clone(), more.running(2, Step::Implement, None)] {
            let milestone = world.milestone();
            assert_eq!(milestone.phase, Phase::Working);
            assert_eq!(milestone.actions, [Action::Merge, Action::Pause]);
            assert_eq!(world.turns(), [], "it does not wait for that");
        }
    }

    #[test]
    fn a_ready_pr_that_conflicts_gets_its_own_work_again() {
        let conflicts = world(vec![mine(1)])
            .landed(1, 700)
            .finished()
            .change(|world| world.read.prs.last_mut().unwrap().merge_state = MergeState::Dirty);
        let milestone = conflicts.milestone();
        assert_eq!(milestone.phase, Phase::Finishing);
        assert!(milestone.pr.unwrap().conflicts);
        // Without the driver it is the owner's: they see the conflict.
        assert_eq!(conflicts.off().milestone().phase, Phase::Ready);
    }

    #[test]
    fn a_question_on_a_ready_pr_comes_before_the_merge() {
        let world = world(vec![mine(1)])
            .landed(1, 700)
            .finished()
            .change(|it| it.read.prs.last_mut().unwrap().labels = vec![NEEDS_DESIGN.to_owned()])
            .item(PR, ItemKind::Question, STOPPED_WITH_QUESTION);
        let milestone = world.milestone();
        assert_eq!(milestone.phase, Phase::Finishing);
        assert_eq!(milestone.own.unwrap().status, Status::Question);
        assert!(milestone.actions.contains(&Action::Merge), "as it was");
        let kinds: Vec<TurnKind> = world.turns().iter().map(|turn| turn.kind).collect();
        assert_eq!(kinds, [TurnKind::Question]);
    }

    #[test]
    fn a_merged_milestone_shows_until_the_owner_has_seen_it() {
        let merged = |left_at| {
            let world = world(Vec::new()).finished().change(|world| {
                world.left_at = left_at;
                world.read.milestones.clear();
                let pr = world.read.prs.last_mut().unwrap();
                pr.state = PrState::Merged;
                pr.merged_at = Some(9_800);
            });
            world.project()
        };
        let milestone = &merged(Some(9_700)).milestones[0];
        assert_eq!(milestone.phase, Phase::Merged);
        assert_eq!(milestone.pr.as_ref().unwrap().number, PR);
        assert_eq!(milestone.url, "https://github.com/o/r/pull/50");
        assert_eq!((milestone.total, milestone.landed), (0, 0));
        assert_eq!(milestone.own.as_ref().unwrap().status, Status::Landed);
        assert_eq!(milestone.actions, []);
        assert_eq!(merged(Some(9_801)).milestones, []);
        assert_eq!(merged(None).milestones.len(), 1);
    }

    #[test]
    fn what_is_left_after_a_merge_can_run_again() {
        let world = world(vec![plain_issue(2)]).finished().change(|world| {
            let pr = world.read.prs.last_mut().unwrap();
            pr.state = PrState::Merged;
            pr.merged_at = Some(9_800);
        });
        let milestone = world.milestone();
        assert_eq!(milestone.phase, Phase::Merged);
        assert_eq!(milestone.actions, [Action::Run]);
        assert_eq!(milestone.can_run, 1);
    }

    #[test]
    fn a_milestone_offers_what_fits_where_it_is() {
        let actions = |world: &World| world.milestone().actions;
        let two = || vec![mine(1), plain_issue(2)];
        assert_eq!(actions(&untouched(two())), [Action::Run]);
        assert_eq!(actions(&untouched(vec![mine(1)])), [], "nothing can run");
        assert_eq!(actions(&world(two())), [Action::Pause]);
        assert_eq!(actions(&world(two()).off()), [Action::Run, Action::Discard]);
        let runs = world(two()).off().running(2, Step::Implement, None);
        assert_eq!(actions(&runs), [Action::Run], "#2 is in the way of Discard");
        let answers = world(two()).off().talk(2, false);
        assert_eq!(actions(&answers), [], "so is its session");
        let cut_off = world(two())
            .off()
            .change(|world| world.state.to_resume = vec![2]);
        assert_eq!(
            actions(&cut_off),
            [Action::Run, Action::Discard],
            "what a restart was to go on with goes with the round"
        );
        // What is in the branch can still become a PR.
        let rest = world(vec![mine(1), mine(2)]).landed(1, 700).off();
        assert_eq!(rest.milestone().can_run, 0);
        assert_eq!(actions(&rest), [Action::Run, Action::Discard]);
    }

    #[test]
    fn a_milestone_of_a_paused_project_can_go_on_or_be_dropped() {
        let actions = |world: &World| world.milestone().actions;
        let paused = world(vec![mine(1), plain_issue(2)]).landed(1, 700).paused();
        let on = [Action::Run, Action::Pause, Action::Discard];
        assert_eq!(actions(&paused), on);
        let off = paused.clone().off();
        assert_eq!(actions(&off), [Action::Run, Action::Discard]);
        // Its session is in the way of that.
        let talks = paused.clone().talk(2, false);
        assert_eq!(actions(&talks), [Action::Run, Action::Pause]);
        let pausing = paused
            .running(2, Step::Implement, None)
            .kept(|kept| kept.run_state = RunState::Pausing);
        assert_eq!(actions(&pausing), [Action::Run, Action::Pause]);
        let ready = world(vec![mine(1)]).landed(1, 700).finished().paused();
        assert!(!actions(&ready).contains(&Action::Run), "it is through");
    }

    #[test]
    fn a_milestone_that_somebody_works_on_elsewhere_cannot_run() {
        let world = untouched(vec![plain_issue(1)]).pr(9, |pr| {
            pr.head_branch = "milestone/m1-other".to_owned();
            pr.base_branch = "main".to_owned();
            pr.body.clear();
        });
        let milestone = world.milestone();
        let reason = "#109 is already open for this milestone, merge or close it first";
        assert_eq!(milestone.refused.as_deref(), Some(reason));
        assert_eq!((milestone.can_run, milestone.actions), (0, vec![]));
    }

    #[test]
    fn a_milestone_counts_what_can_run_and_what_needs_a_decision() {
        let after = |number, blocker| with(number, |it| it.blocked_by = vec![open(blocker)]);
        let world = untouched(vec![
            plain_issue(1),
            after(2, 1),
            labelled(3, NEEDS_DESIGN),
            after(4, 3),
            mine(5),
        ]);
        let milestone = world.milestone();
        assert_eq!(milestone.total, 5);
        assert_eq!(milestone.landed, 0);
        assert_eq!(milestone.can_run, 2, "#1 and then #2");
        assert_eq!(milestone.need_decision, 1);
    }

    #[test]
    fn a_milestone_counts_what_the_owner_took_themselves() {
        let theirs = with(5, |issue| issue.assignees = vec!["alice".to_owned()]);
        let world = world(vec![mine(1), mine(2), mine(3), plain_issue(4), theirs])
            .pr(1, |pr| pr.base_branch = "main".to_owned())
            // The driver assigns the owner to what it works on.
            .running(3, Step::Implement, None);
        assert_eq!(world.why(3).0, Status::Working);
        assert_eq!(world.milestone().yours, 2);
    }

    #[test]
    fn issues_stand_in_the_order_they_are_taken() {
        let blocks = |number, blocked: &[u64]| {
            with(number, |issue| {
                issue.blocking = blocked.iter().map(|on| open(*on)).collect();
            })
        };
        let after = |number, blockers: &[u64]| {
            with(number, |issue| {
                issue.blocked_by = blockers.iter().map(|on| open(*on)).collect();
            })
        };
        let world = world(vec![
            mine(1),
            after(2, &[5, 6]),
            plain_issue(3),
            mine(4),
            blocks(5, &[2]),
            blocks(6, &[2, 9]),
        ])
        .landed(4, 700)
        .landed(1, 800);
        let numbers = |world: &World| -> Vec<u64> {
            let issues = world.milestone().issues;
            issues.iter().map(|row| row.number).collect()
        };
        assert_eq!(numbers(&world), [6, 5, 2, 3, 4, 1]);
        let circle = untouched(vec![after(1, &[2]), after(2, &[1]), plain_issue(3)]);
        assert_eq!(numbers(&circle), [3, 1, 2]);
    }

    #[test]
    fn every_open_issue_is_in_one_place() {
        let loose = with(1, |issue| issue.milestone = None);
        let idea = with(2, |issue| {
            issue.milestone = None;
            issue.labels = vec![IDEA.to_owned()];
        });
        let closed = with(3, |issue| issue.milestone = Some("M0: Done".to_owned()));
        let world = world(vec![loose, idea, closed, labelled(4, IDEA)]);
        let project = world.project();
        let numbers =
            |rows: &[IssueRow]| -> Vec<u64> { rows.iter().map(|row| row.number).collect() };
        assert_eq!(numbers(&project.loose), [1, 3], "an idea is no work yet");
        assert_eq!(numbers(&project.milestones[0].issues), [4]);
        // GitHub also lists milestones without an open issue.
        let empty = untouched(Vec::new());
        assert_eq!(empty.project().milestones, []);
    }

    #[test]
    fn a_title_loses_its_code() {
        for (title, code, name) in [
            ("M54: Cooking scales", Some("M54"), "Cooking scales"),
            ("M54 Cooking scales", Some("M54"), "Cooking scales"),
            ("M54 \u{2013} Cooking", Some("M54"), "Cooking"),
            ("ABC1: x", Some("ABC1"), "x"),
            ("M54", Some("M54"), ""),
            ("M54a Cooking", None, "M54a Cooking"),
            ("ABCD1: x", None, "ABCD1: x"),
            ("Mesh LODs", None, "Mesh LODs"),
            ("54: x", None, "54: x"),
            ("", None, ""),
        ] {
            assert_eq!(milestone_title(title), (code, name), "{title:?}");
        }
        assert_eq!(issue_title("M54: Add forces"), "Add forces");
        assert_eq!(
            issue_title("BC7 encoder for textures"),
            "BC7 encoder for textures"
        );
        assert_eq!(issue_title("M54:"), "M54:");
    }

    // PRs and steps.

    #[test]
    fn a_pr_lists_what_is_open_on_it_and_who_else_said_something() {
        let said = |path: Option<&str>, author: &str, text: &str| Remark {
            path: path.map(str::to_owned),
            author: author.to_owned(),
            text: text.to_owned(),
            url: format!("https://github.com/o/r/pull/101#{text}"),
        };
        let row = world(vec![mine(1)])
            .passed(1)
            .pr(1, |pr| {
                pr.findings = vec![
                    said(Some("a.rs"), "Owner", "by-a-session"),
                    said(Some("b.rs"), "eve", "by-eve"),
                    said(None, "ghost", "review"),
                    said(None, "owner", "summary"),
                ];
            })
            .row(1);
        let findings = row.pr.unwrap().findings;
        let found: Vec<_> = findings
            .iter()
            .map(|on| (on.path.as_deref(), on.by.as_deref(), on.text.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (Some("a.rs"), None, "by-a-session"),
                (Some("b.rs"), Some("eve"), "by-eve"),
                (None, Some("ghost"), "review"),
            ]
        );
        assert_eq!(findings[1].url, "https://github.com/o/r/pull/101#by-eve");
    }

    #[test]
    fn a_pr_shows_what_the_owner_decides_by() {
        let row = world(vec![mine(1)])
            .off()
            .alone(1, true)
            .passed(1)
            .pr(1, |pr| {
                pr.base_branch = "main".to_owned();
                pr.ci = CiStatus::Failure;
                pr.unresolved_threads = 1;
                pr.resolved_threads = 4;
                pr.body = "Adds forces.\n\n**Decided for you**\n- Meters. To undo: `units.rs`\n\n\
                           **Try it**\nRun it.\n\nCloses #1"
                    .to_owned();
            })
            .row(1);
        let expected = Pr {
            number: 101,
            url: "https://github.com/o/r/pull/101".to_owned(),
            head: "abc123".to_owned(),
            into: "main".to_owned(),
            draft: false,
            checks: Checks::Failed,
            conflicts: false,
            files: 3,
            added: 10,
            removed: 2,
            open_threads: 1,
            resolved_threads: 4,
            findings: Vec::new(),
            before_merging: Vec::new(),
            summary: Some("Adds forces.".to_owned()),
            decided: vec![Decision {
                issue: None,
                text: "Meters.".to_owned(),
                undo: Some("`units.rs`".to_owned()),
            }],
            changed_checks: Vec::new(),
            try_it: Some("Run it.".to_owned()),
        };
        assert_eq!(row.pr, Some(expected));
    }

    #[test]
    fn a_milestones_pr_has_the_decisions_of_its_issues_too() {
        let decides = |text: &str| format!("**Decided for you**\n- {text}");
        let world = world(vec![mine(1), mine(2)])
            .landed(1, 800)
            .landed(2, 700)
            .round_pr(|pr| pr.body = decides("the finish session's"))
            .change(|world| {
                for number in [1, 2] {
                    let body = format!("{}\n\nCloses #{number}", decides(&format!("of #{number}")));
                    let mut prs = world.read.prs.iter_mut();
                    prs.find(|pr| pr.number == number + 100).unwrap().body = body;
                }
            });
        let decided = world.milestone().pr.unwrap().decided;
        let decided: Vec<(Option<u64>, &str)> = decided
            .iter()
            .map(|one| (one.issue, one.text.as_str()))
            .collect();
        assert_eq!(
            decided,
            [
                (Some(2), "of #2"),
                (Some(1), "of #1"),
                (None, "the finish session's")
            ]
        );
    }

    #[test]
    fn a_milestones_pr_has_the_checks_that_its_commits_changed() {
        let commit = |sha: &str, removed| Commit {
            sha: sha.to_owned(),
            parent: "p".to_owned(),
            files: vec![FileChange {
                path: "tests/a.rs".to_owned(),
                kind: ChangeKind::Changed,
                lines: Some((0, removed)),
            }],
        };
        let world = world(vec![mine(1)])
            .landed(1, 700)
            .change(|world| {
                world.read.prs[0].merge_commit = Some("m1".to_owned());
                let commits = vec![commit("m1", 7), commit("0123456789", 2)];
                world.state.commits = Arc::new([(ROUND.to_owned(), commits)].into());
                world.state.watched.tests = vec!["tests/**".to_owned()];
            })
            .round_pr(|_| {});
        let line = |issue, commits: &[&str], what: &str| ChangedChecks {
            issue,
            commits: commits.iter().map(|sha| (*sha).to_owned()).collect(),
            files: vec![ChangedFile {
                path: "tests/a.rs".to_owned(),
                what: what.to_owned(),
            }],
            more: 0,
        };
        let expected = [line(Some(1), &[], "−7"), line(None, &["0123456"], "−2")];
        assert_eq!(world.milestone().pr.unwrap().changed_checks, expected);
        assert_eq!(world.row(1).pr.unwrap().changed_checks, []);
        let off = world.change(|world| world.state.watched.tests.clear());
        assert_eq!(off.milestone().pr.unwrap().changed_checks, []);
    }

    #[test]
    fn a_pr_shows_what_the_owner_has_to_do_before_the_merge() {
        let asks = |text: &str| format!("**Before merging**\n- {text}");
        let milestone = world(vec![mine(1), mine(2)])
            .landed(1, 700)
            .landed(2, 800)
            .round_pr(|pr| {
                pr.body = format!(
                    "{}\n\n<!-- afterhours:issues -->\n**Before merging**\n- #1: Add the key.\n\
                     <!-- /afterhours:issues -->",
                    asks("Restart it.")
                );
            })
            .change(|world| {
                let mut prs = world.read.prs.iter_mut();
                let pr = prs.find(|pr| pr.number == 101).unwrap();
                pr.body = format!("{}\n\nCloses #1", asks("Add the key."));
            });
        let before = |issue, text: &str| Before {
            issue,
            text: text.to_owned(),
        };
        assert_eq!(
            milestone.milestone().pr.unwrap().before_merging,
            [before(Some(1), "Add the key."), before(None, "Restart it.")]
        );
        let alone = world(vec![mine(1)])
            .off()
            .alone(1, true)
            .passed(1)
            .pr(1, |pr| {
                pr.base_branch = "main".to_owned();
                pr.body = format!("{}\n\nCloses #1", asks("Add the key."));
            });
        assert_eq!(
            alone.row(1).pr.unwrap().before_merging,
            [before(None, "Add the key.")]
        );
    }

    /// It offers the same merge.
    #[test]
    fn a_milestones_own_work_shows_the_same_pr_as_the_milestone() {
        let asks = "**Before merging**\n- Add the key.\n\n**Decided for you**\n- Meters.";
        let world = world(vec![mine(1)])
            .landed(1, 700)
            .change(|world| world.read.prs[0].body = format!("{asks}\n\nCloses #1"))
            .finished();
        let own = world.own();
        assert!(own.actions.contains(&Action::Merge));
        let pr = own.pr.unwrap();
        assert_eq!(pr.before_merging.len(), 1);
        assert_eq!(pr.decided.len(), 1);
        assert_eq!(Some(pr), world.milestone().pr);
    }

    #[test]
    fn a_comment_by_someone_else_on_the_issue_shows_with_what_is_open_on_its_pr() {
        let commented = with(1, |issue| {
            issue.assignees = vec![OWNER.to_owned()];
            issue.comment_authors = vec![OWNER.to_owned(), "eve".to_owned(), "Eve".to_owned()];
            issue.comment_count = 3;
        });
        let world = world(vec![commented])
            .ran(1, Step::Review, Some(Outcome::Done))
            .passed(1)
            .pr(1, |_| {});
        let look = is(Status::Look, "eve commented on the issue");
        assert_eq!(world.why(1), look);
        let row = world.row(1);
        let findings = row.pr.unwrap().findings;
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].by.as_deref(), Some("eve"));
        assert_eq!(findings[0].url, row.url);
        assert_eq!(findings[0].path, None);
    }

    #[test]
    fn a_single_issue_whose_pr_is_a_draft_needs_a_look() {
        let world = world(vec![mine(1)])
            .off()
            .alone(1, true)
            .ran(1, Step::Review, Some(Outcome::Done))
            .passed(1)
            .pr(1, |pr| {
                pr.base_branch = "main".to_owned();
                pr.draft = true;
            });
        assert_eq!(world.why(1), is(Status::Look, "Its PR is a draft"));
        assert_eq!(world.actions(1), and_session(&[Action::Continue]));
    }

    #[test]
    fn a_step_names_the_transcript_that_tells_about_it() {
        let world = world(vec![mine(1)])
            .step(1, Step::Implement, Some(Outcome::Failed), |step| {
                step.session_id = None;
            })
            .ran(1, Step::Implement, Some(Outcome::Done))
            .step(1, Step::Review, None, |step| step.session_id = None)
            .passed(1)
            .step(1, Step::Ci, None, |step| step.session_id = None);
        let files = |world: &World| -> Vec<Option<String>> {
            let steps = world.row(1).steps.into_iter();
            steps.map(|step| step.transcript).collect()
        };
        let named = |name: &str| Some(name.to_owned());
        let before = vec![
            named("setup.log"),
            named("implement-2.jsonl"),
            named("review-1.jsonl"),
            None,
        ];
        let mut now = files(&world);
        assert_eq!(now.pop(), Some(None), "CI only waits");
        assert_eq!(now, before);
        let fixes = world.running(1, Step::Ci, Some("ci-2.jsonl"));
        assert_eq!(files(&fixes).last(), Some(&named("ci-2.jsonl")));
        assert_eq!(files(&fixes)[..4], before);
        let step = &fixes.row(1).steps[1];
        assert_eq!((step.attempt, step.started_at), (2, 220));
        assert_eq!(step.outcome, Some(StepOutcome::Done));
    }

    #[test]
    fn a_step_of_the_gate_shows_its_output_until_a_session_fixes_it() {
        let ran = |took, exit_code| GateRun {
            command: "ctest".to_owned(),
            head: "r0".to_owned(),
            took,
            exit_code,
        };
        let shows = |outcome, gate: Option<GateRun>, session: Option<&str>| {
            let world = world(vec![mine(1)]).step(1, Step::Gate, outcome, |step| {
                step.gate = gate;
                step.session_id = session.map(str::to_owned);
            });
            let step = world.row(1).steps.remove(0);
            (step.transcript, step.note)
        };
        let file = |name: &str| (Some(name.to_owned()), None);
        let note = |text: &str| (None, Some(text.to_owned()));
        let done = Some(Outcome::Done);
        let failed = Some(Outcome::Failed);
        let killed = Some(Outcome::Killed);
        let passed = Some(ran(Some(9), Some(0)));
        let red = Some(ran(Some(9), Some(1)));
        let cut = Some(ran(None, None));
        assert_eq!(shows(done, passed, None), file("gate-1.log"));
        assert_eq!(shows(failed, red.clone(), None), file("gate-1.log"));
        assert_eq!(shows(done, red, Some("s")), file("gate-1.jsonl"));
        for outcome in [None, killed] {
            assert_eq!(shows(outcome, cut.clone(), None), file("gate-1.log"));
            let before = note("It ended before the gate ran.");
            assert_eq!(shows(outcome, None, None), before);
        }
        // The worktree was not as it is on GitHub.
        assert_eq!(shows(failed, cut, None), note("The gate did not run."));
        assert_eq!(shows(failed, None, None), note("The gate did not run."));
    }

    #[test]
    fn a_step_without_a_session_says_how_it_ended() {
        let waits = |outcome| {
            world(vec![mine(1)])
                .ran(1, Step::Review, Some(Outcome::Done))
                .step(1, Step::Ci, outcome, |step| step.session_id = None)
        };
        let checks = |outcome, ci| waits(outcome).pr(1, |pr| pr.ci = ci);
        let done = Some(Outcome::Done);
        let failed = Some(Outcome::Failed);
        for (world, says) in [
            (
                checks(done, CiStatus::Success),
                "No session was needed: the checks on GitHub passed.",
            ),
            (
                checks(done, CiStatus::None),
                "No checks ran on this pull request.",
            ),
            (
                checks(done, CiStatus::Pending),
                "No session was needed. The checks on GitHub run again.",
            ),
            (
                checks(done, CiStatus::Failure),
                "The checks on GitHub are red.",
            ),
            (
                checks(failed, CiStatus::Failure),
                "The checks on GitHub are red.",
            ),
            (waits(done), "No session was needed."),
            (waits(failed), "No session ran in this step."),
            (
                waits(Some(Outcome::Killed)),
                "It was stopped before its checks were through.",
            ),
            (
                waits(None),
                "It was cut off while it waited for its checks.",
            ),
        ] {
            let steps = world.row(1).steps;
            assert_eq!(steps[0].note, None, "its session tells");
            assert_eq!(steps[1].note.as_deref(), Some(says));
        }
        let runs = waits(None).running(1, Step::Ci, None);
        assert_eq!(runs.row(1).steps[1].note, None, "it still waits");
        // What the checks say now is not about a step before the last one.
        let more = checks(done, CiStatus::Failure).ran(1, Step::Review, done);
        assert_eq!(
            more.row(1).steps[1].note.as_deref(),
            Some("No session was needed here. The work went on in the next step.")
        );
    }

    #[test]
    fn the_worktree_is_the_newest_steps() {
        let world = world(vec![mine(1)])
            .ran(1, Step::Implement, Some(Outcome::Done))
            .step(1, Step::Review, None, |step| step.worktree = None);
        let state = world.state();
        let path = PathBuf::from("C:/r.worktrees/1");
        assert_eq!(worktree(&state, 1), Some(path));
        assert_eq!(worktree(&state, 2), None);
    }

    // The project.

    #[test]
    fn a_project_shows_before_its_first_read() {
        let world = world(Vec::new());
        let project = project(&world.state, &world.about());
        assert_eq!((project.id.as_str(), project.name.as_str()), ("o/r", "R"));
        assert_eq!(project.repo.as_deref(), Some("O/R"));
        assert_eq!((project.read_at, project.milestones), (None, vec![]));
        let read = world.project();
        assert_eq!(read.repo.as_deref(), Some("o/r"), "as GitHub spells it");
        assert_eq!(read.default_branch, "main");
        assert_eq!(read.read_at, Some(9_000));
    }

    #[test]
    fn the_activity_is_the_run_state_unless_something_runs_all_the_same() {
        let of = |run_state| {
            let world = world(vec![mine(1)]).kept(|kept| kept.run_state = run_state);
            let runs = world.clone().running(1, Step::Ci, None);
            (activity(&world.state), activity(&runs.state))
        };
        assert_eq!(of(RunState::Idle), (Activity::Off, Activity::Working));
        assert_eq!(of(RunState::Running).0, Activity::Working);
        assert_eq!(of(RunState::Pausing).1, Activity::Pausing);
        assert_eq!(of(RunState::Paused).0, Activity::Paused);
    }

    #[test]
    fn a_pause_after_failures_names_the_issues() {
        let paused = world(vec![mine(1), mine(2)])
            .paused()
            .item(1, ItemKind::Failed, "x")
            .item(2, ItemKind::Failed, "y");
        assert_eq!(paused.project().paused_because, None, "the owner's pause");
        let by_itself = paused.item(2, ItemKind::Paused, PAUSED_AFTER_FAILURES);
        let because = by_itself.project().paused_because;
        let text = "#1 and #2 failed one after the other";
        assert_eq!(because.as_deref(), Some(text));
        let dealt_with = by_itself.kept(|kept| kept.items.retain(|item| item.issue != 1));
        let because = dealt_with.project().paused_because;
        assert_eq!(because.as_deref(), Some("Two failures in a row"));
    }

    /// The owner had both go on, and nothing would tell them that the project still rests.
    #[test]
    fn a_pause_after_failures_waits_for_the_owner_until_they_resume() {
        use crate::state::{Ending, Event, Order, apply, apply_event};
        let kinds = |world: &World| -> Vec<TurnKind> {
            let turns = world.turns();
            turns.iter().map(|turn| turn.kind).collect()
        };
        let failed = world(vec![mine(1), mine(2)])
            .ran(1, Step::Implement, Some(Outcome::Failed))
            .ran(2, Step::Implement, Some(Outcome::Failed))
            .change(|world| {
                for issue in [1, 2] {
                    let ending = Ending::Failed("Its last step failed".to_owned());
                    let title = format!("Issue {issue}");
                    let ended = Event::Ended {
                        issue,
                        title,
                        ending,
                    };
                    apply_event(&mut world.state, ended, 5_000 + issue);
                }
            });
        let both = [TurnKind::Failed, TurnKind::Failed, TurnKind::Paused];
        assert_eq!(kinds(&failed), both);
        let mut back = failed.change(|world| {
            for issue in [1, 2] {
                let on = Some(the_milestone());
                apply(&mut world.state, Order::GivenBack { issue, on }, NOW).unwrap();
            }
            for issue in &mut world.read.issues {
                issue.assignees.clear();
            }
        });
        assert_eq!(kinds(&back), [TurnKind::Paused]);
        assert_eq!(back.why(2), is(Status::Next, "Starts when you resume"));
        apply(&mut back.state, Order::Resume, NOW).unwrap();
        assert_eq!(kinds(&back), []);
    }

    #[test]
    fn what_keeps_the_project_from_going_on_is_a_problem() {
        let kinds = |change: &dyn Fn(&mut DriverState)| -> Vec<(ProblemKind, Option<Fix>)> {
            let world = world(vec![plain_issue(1)]);
            let mut state = world.state();
            change(&mut state);
            let project = project(&state, &world.about());
            let problems = project.problems.iter();
            assert!(problems.clone().all(|problem| problem.text.ends_with('.')));
            problems
                .map(|problem| (problem.kind, problem.fix))
                .collect()
        };
        let error = |text: &str, offline| {
            let text = text.to_owned();
            move |state: &mut DriverState| {
                let text = text.clone();
                state.read_error = Some(ReadError { text, offline });
            }
        };
        let retry = Some(Fix::Retry);
        assert_eq!(kinds(&|_| {}), []);
        assert_eq!(kinds(&error("x", true)), [(ProblemKind::Offline, retry)]);
        let signed_out = [(ProblemKind::GhSignedOut, Some(Fix::SignInGithub))];
        let refused = "GitHub answered 401 Unauthorized: Bad credentials";
        assert_eq!(kinds(&error(refused, false)), signed_out);
        let no_token = "`gh auth token` failed: no oauth token found for github.com";
        assert_eq!(kinds(&error(no_token, false)), signed_out);
        let gone = "Could not resolve to a Repository";
        assert_eq!(kinds(&error(gone, false)), [(ProblemKind::NoAccess, retry)]);
        let log = |state: &mut DriverState| state.log_error = Some("the disk is full".to_owned());
        assert_eq!(kinds(&log), [(ProblemKind::Storage, retry)]);
        let stuck = |state: &mut DriverState| {
            let reason = "GitHub did not open its pull request: x".to_owned();
            state.stuck.insert(TITLE.to_owned(), reason);
        };
        assert_eq!(kinds(&stuck), [(ProblemKind::NoAccess, retry)]);
        let off = |state: &mut DriverState| {
            stuck(state);
            state.kept.entries[0].on = false;
        };
        assert_eq!(kinds(&off), [], "it needs nothing now");
    }

    // What waits for the owner and what runs.

    #[test]
    fn everything_that_waits_for_the_owner_is_a_turn() {
        let titled = |number, change: fn(&mut Issue)| {
            with(number, |issue| {
                issue.title = format!("M1.{number}: Issue {number}");
                issue.assignees = vec![OWNER.to_owned()];
                change(issue);
            })
        };
        let world = world(vec![
            titled(1, |issue| issue.labels = vec![NEEDS_DESIGN.to_owned()]),
            titled(2, |_| {}),
            titled(3, |_| {}),
            titled(4, |_| {}),
            mine(5),
        ])
        .off()
        .ran(1, Step::Implement, Some(Outcome::Stopped))
        .item(1, ItemKind::Question, STOPPED_WITH_QUESTION)
        .ran(2, Step::Review, Some(Outcome::Failed))
        .item(2, ItemKind::Failed, "Its review failed")
        .passed(3)
        .pr(3, |pr| pr.unresolved_threads = 1)
        .item(3, ItemKind::Look, "The review left one finding open")
        .alone(4, true)
        .passed(4)
        .pr(4, |pr| pr.base_branch = "main".to_owned())
        .landed(5, 700)
        .finished()
        .item(77, ItemKind::WorktreeKept, "it has uncommitted changes")
        .item(78, ItemKind::WorktreeSeen, "it has uncommitted changes")
        .item(2, ItemKind::Paused, PAUSED_AFTER_FAILURES);
        let turns = world.turns();
        let listed: Vec<(TurnKind, Subject, &str, u64)> = turns
            .iter()
            .map(|turn| (turn.kind, turn.subject.clone(), &*turn.title, turn.since))
            .collect();
        // The longest wait first. The issue's own title says M1.4, which is no code.
        assert_eq!(
            listed,
            [
                (TurnKind::Merge, Subject::Issue(4), "M1.4: Issue 4", 245),
                (
                    TurnKind::Question,
                    Subject::Issue(1),
                    "M1.1: Issue 1",
                    5_001
                ),
                (TurnKind::Failed, Subject::Issue(2), "M1.2: Issue 2", 5_002),
                (
                    TurnKind::Paused,
                    Subject::Project,
                    "Two failures in a row",
                    5_002
                ),
                (TurnKind::Look, Subject::Issue(3), "M1.3: Issue 3", 5_003),
                (
                    TurnKind::WorktreeKept,
                    Subject::Issue(77),
                    "M1.1: Issue 77",
                    5_077
                ),
                (
                    TurnKind::Merge,
                    Subject::Milestone(TITLE.to_owned()),
                    "Physics",
                    9_500
                ),
            ]
        );
        assert!(turns.iter().all(|turn| turn.project == "o/r"));
        let reasons: Vec<_> = turns.iter().filter_map(|on| on.reason.as_deref()).collect();
        assert_eq!(
            reasons,
            ["it has uncommitted changes"],
            "why a worktree stays"
        );
    }

    #[test]
    fn the_own_works_question_is_the_milestones() {
        for (kind, turn, label) in [
            (ItemKind::Question, TurnKind::Question, true),
            (ItemKind::Failed, TurnKind::Failed, false),
        ] {
            let world = world(vec![mine(1)])
                .landed(1, 700)
                .round_pr(|pr| {
                    pr.labels.extend(label.then(|| NEEDS_DESIGN.to_owned()));
                })
                .ran(PR, Step::Finish, Some(Outcome::Failed))
                .item(PR, kind, "x");
            let turns = world.turns();
            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].kind, turn);
            assert_eq!(turns[0].subject, Subject::Milestone(TITLE.to_owned()));
            assert_eq!(turns[0].title, "Physics");
        }
    }

    #[test]
    fn what_runs_says_what_it_does_now() {
        let world = world(vec![mine(1), mine(2)])
            .landed(1, 700)
            .round_pr(|_| {})
            .running(2, Step::Review, Some("review-1.jsonl"))
            .running(PR, Step::Ci, None);
        let state = world.state();
        let works = working(&state, &world.project());
        let expected = |subject, title: &str, step| Work {
            project: "o/r".to_owned(),
            subject,
            title: title.to_owned(),
            step,
            since: 8_000,
            now: Some("Edit a.rs".to_owned()),
        };
        assert_eq!(
            works,
            [
                expected(Subject::Issue(2), "Issue 2", Step::Review),
                expected(Subject::Milestone(TITLE.to_owned()), "Physics", Step::Ci),
            ]
        );
    }

    // History.

    /// The history as time, kind and issue.
    fn events(world: &World) -> Vec<(u64, MomentKind, Option<u64>)> {
        let history = world.milestone().history.into_iter();
        history
            .map(|moment| (moment.at, moment.kind, moment.issue))
            .collect()
    }

    #[test]
    fn the_history_tells_how_each_issue_went() {
        use MomentKind::{Asked, Failed, Landed, Started, Stopped};
        let world = world(vec![mine(1), mine(2)])
            .ran(1, Step::Implement, Some(Outcome::Stopped))
            .ran(1, Step::Implement, Some(Outcome::Killed))
            .ran(1, Step::Implement, Some(Outcome::Done))
            .ran(1, Step::Review, Some(Outcome::Failed))
            .ran(1, Step::Review, Some(Outcome::Done))
            .landed(1, 700)
            .ran(2, Step::Implement, None);
        let expected = [
            (100, Started, None),
            (210, Started, Some(1)),
            (215, Asked, Some(1)),
            (220, Started, Some(1)),
            (225, Stopped, Some(1)),
            (230, Started, Some(1)),
            (245, Failed, Some(1)),
            (250, Started, Some(1)),
            (270, Started, Some(2)),
            (700, Landed, Some(1)),
        ];
        assert_eq!(events(&world), expected);
        let history = world.milestone().history;
        assert_eq!(history.last().unwrap().size, Some((10, 2)));
        assert_eq!(history[0].size, None);
    }

    #[test]
    fn the_history_ends_with_the_pr_that_is_ready_and_then_merged() {
        use MomentKind::{Landed, Merged, Ready, Started};
        // Its issue is closed by now.
        let merged = world(Vec::new()).landed(1, 280).finished().change(|world| {
            let pr = world.read.prs.last_mut().unwrap();
            pr.state = PrState::Merged;
            pr.merged_at = Some(9_800);
        });
        let expected = [
            (100, Started, None),
            (210, Started, Some(1)),
            (220, Started, Some(PR)),
            (280, Landed, Some(1)),
            (9_500, Ready, None),
            (9_800, Merged, None),
        ];
        assert_eq!(events(&merged), expected);
    }

    #[test]
    fn a_pr_is_ready_only_when_ci_passed_at_the_end() {
        let kinds = |world: World| -> Vec<MomentKind> {
            let steps = &world.steps[&PR];
            let steps: Vec<&StepRecord> = steps.iter().collect();
            let moments = moments(&steps, true, false).into_iter();
            moments.map(|(_, kind)| kind).collect()
        };
        use MomentKind::{Failed, Ready, Started};
        let finish = || world(Vec::new()).ran(PR, Step::Finish, Some(Outcome::Done));
        assert_eq!(kinds(finish().passed(PR)), [Started, Ready]);
        // It conflicted, a session resolved that, and CI passed.
        let fixed = finish()
            .passed(PR)
            .ran(PR, Step::Ci, Some(Outcome::Done))
            .passed(PR);
        assert_eq!(kinds(fixed), [Started, Ready]);
        let conflicts = finish()
            .passed(PR)
            .step(PR, Step::Ci, Some(Outcome::Failed), |step| {
                step.session_id = None;
            });
        assert_eq!(kinds(conflicts), [Started, Failed]);
        let changes = finish()
            .passed(PR)
            .ran(PR, Step::Finish, Some(Outcome::Done))
            .passed(PR);
        assert_eq!(kinds(changes), [Started, Ready, Started, Ready]);
    }

    #[test]
    fn a_round_the_owner_threw_away_has_no_history() {
        let world = world(vec![mine(1)])
            .ran(1, Step::Implement, Some(Outcome::Done))
            .landed(1, 700)
            .kept(|kept| {
                kept.rounds[0].discarded_at = Some(1_000);
                kept.rounds[0].tidied = true;
            });
        assert_eq!(events(&world), []);
        let again = world.kept(|kept| {
            let round = Round::new(TITLE, "milestone/m1-2", NOW - 1);
            kept.rounds.push(round);
        });
        assert_eq!(events(&again), [(NOW - 1, MomentKind::Started, None)]);
    }

    #[test]
    fn a_long_history_keeps_its_end() {
        let mut world = world(vec![mine(1)]);
        for _ in 0..40 {
            world = world.ran(1, Step::Implement, Some(Outcome::Killed));
        }
        let events = events(&world);
        assert_eq!(events.len(), HISTORY);
        assert_eq!(events.last(), Some(&(605, MomentKind::Stopped, Some(1))));
    }

    // The view and the driver agree.

    /// A small source of numbers that is the same in every run of the tests.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, most: u64) -> u64 {
            // A step of splitmix64.
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut mixed = self.0;
            mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (mixed ^ (mixed >> 31)) % most
        }

        /// Once in `of` times.
        fn hits(&mut self, of: u64) -> bool {
            self.below(of) == 0
        }
    }

    const OTHER: &str = "M2: Sound";
    const OTHER_ROUND: &str = "milestone/m2-sound";

    /// Two milestones and some loose issues in any state the driver can meet them in.
    fn any_world(dice: &mut Dice) -> World {
        let mut made = world(Vec::new());
        // Whether each milestone is on and has a round.
        let first = dice.below(3);
        if first == 0 {
            made.state.kept = Kept {
                run_state: RunState::Running,
                ..Kept::default()
            };
        }
        if first == 1 {
            made.state.kept.entries[0].on = false;
        }
        let second = dice.below(3);
        if second > 0 {
            let kept = &mut made.state.kept;
            kept.rounds.push(Round::new(OTHER, OTHER_ROUND, 100));
            kept.entries.push(Switch {
                entry: Entry::Milestone(OTHER.to_owned()),
                on: second > 1,
            });
            made.read
                .branches
                .insert(OTHER_ROUND.to_owned(), level("q0"));
        }
        let round_of = |milestone: Option<&str>, kept: &Kept| {
            let round = milestone.and_then(|title| kept.round(title));
            round.map(|round| round.branch.clone())
        };

        let count = 2 + dice.below(7);
        for number in 1..=count {
            let milestone = match dice.below(5) {
                0 => None,
                1 | 2 => Some(OTHER),
                _ => Some(TITLE),
            };
            let mut issue = with(number, |issue| {
                issue.milestone = milestone.map(str::to_owned);
            });
            if dice.hits(3) {
                issue.labels.push(format!("area/{}", dice.below(2)));
            }
            // Never in a circle: such issues wait for good.
            for blocker in 1..number {
                if dice.hits(5) {
                    issue.blocked_by.push(open(blocker));
                }
            }
            let alone = milestone.is_none() || dice.hits(8);
            if alone && dice.hits(2) {
                made = made.alone(number, !dice.hits(4));
            }
            let singles = made.state.kept.singles();
            let round = round_of(milestone, &made.state.kept);
            let round = round.filter(|_| !singles.contains(&number));
            let into = round.clone().unwrap_or_else(|| "main".to_owned());
            let is_single = singles.contains(&number);
            let me = || vec![OWNER.to_owned()];
            let done = Some(Outcome::Done);
            match dice.below(16) {
                0 => issue.labels.push(NEEDS_DESIGN.to_owned()),
                1 => issue.labels.push(IDEA.to_owned()),
                2 => issue.author = Some("alice".to_owned()),
                3 => issue.assignees = me(),
                4 => issue.body = "Outline · later".to_owned(),
                5 => {
                    issue.assignees = me();
                    made = made.ran(number, Step::Review, Some(Outcome::Failed)).item(
                        number,
                        ItemKind::Failed,
                        "It failed",
                    );
                }
                6 => {
                    issue.labels.push(NEEDS_DESIGN.to_owned());
                    made = made
                        .ran(number, Step::Implement, Some(Outcome::Stopped))
                        .item(number, ItemKind::Question, STOPPED_WITH_QUESTION);
                }
                // Handed back, with and without a PR.
                7 => made = made.ran(number, Step::Implement, Some(Outcome::Killed)),
                8 if round.is_some() || is_single => {
                    made = made
                        .ran(number, Step::Review, Some(Outcome::Failed))
                        .pr(number, |pr| pr.base_branch = into);
                }
                9 if round.is_some() => {
                    issue.assignees = me();
                    made = made.passed(number).pr(number, |pr| {
                        pr.base_branch = into;
                        pr.state = PrState::Merged;
                        pr.merged_at = Some(700);
                    });
                }
                // Through, and in every state its PR can be in.
                10 | 11 if round.is_some() || is_single => {
                    issue.assignees = me();
                    let state = dice.below(5);
                    made = made
                        .step(number, Step::Ci, done, |step| step.session_id = None)
                        .pr(number, |pr| {
                            pr.base_branch = into;
                            match state {
                                0 => pr.unresolved_threads = 1,
                                1 => pr.ci = CiStatus::Pending,
                                2 => pr.behind = Some(2),
                                3 => pr.merge_state = MergeState::Dirty,
                                _ => {}
                            }
                        });
                    if round.is_some() && dice.hits(4) {
                        made = made.item(number, ItemKind::Failed, "GitHub refused the merge");
                    }
                }
                12 if round.is_some() || is_single => {
                    issue.assignees = me();
                    made = made.ran(number, Step::Implement, None).running(
                        number,
                        Step::Implement,
                        None,
                    );
                    let entry = made.state.kept.entry_of(&issue);
                    made.state.running.last_mut().unwrap().entry = entry;
                }
                13 if round.is_some() || is_single => {
                    issue.assignees = me();
                    made = made.ran(number, Step::Implement, None);
                    made.state.to_resume.push(number);
                }
                _ => {}
            }
            made.read.issues.push(issue);
        }
        made.read.milestones.push(github::Milestone {
            number: 2,
            title: OTHER.to_owned(),
            ..made.read.milestones[0].clone()
        });
        made
    }

    /// The driver's rules played to their end, with sessions that always do what they should.
    #[derive(Clone)]
    struct Play {
        read: Snapshot,
        kept: Kept,
        log: LastSteps,
        busy: Vec<Busy>,
        /// What started or went on because it was its turn.
        taken: BTreeSet<u64>,
        /// Those too that ran before.
        through: BTreeSet<u64>,
    }

    impl Play {
        fn of(state: &DriverState) -> Self {
            Self {
                read: Snapshot::clone(state.snapshot.as_ref().unwrap()),
                kept: state.kept.clone(),
                log: last_steps(state),
                busy: busy(state),
                taken: BTreeSet::new(),
                through: BTreeSet::new(),
            }
        }

        fn scene(&self) -> Scene<'_> {
            Scene {
                snapshot: &self.read,
                kept: &self.kept,
                owner: OWNER,
                log: &self.log,
                busy: &self.busy,
            }
        }

        /// The next issue the driver lands or takes.
        fn next(&self) -> Option<u64> {
            let scene = self.scene();
            let lands = |issue: &&Issue| {
                let entry = self.kept.entry_of(issue);
                let refused = self.kept.item(issue.number, ItemKind::Failed).is_some();
                self.kept.is_on(&entry)
                    && !refused
                    && open_pr(issue).is_some_and(|pr| {
                        let gate = landing::gate_for(issue, pr, &scene);
                        !matches!(gate, Landing::Look(_) | Landing::Wait(_))
                    })
            };
            if let Some(issue) = self.read.issues.iter().find(lands) {
                return Some(issue.number);
            }
            match choose(&scene, &BTreeSet::new()) {
                Choice::Start(issue) | Choice::Continue { issue, .. } => Some(issue.number),
                Choice::Idle => None,
            }
        }

        /// The issue's run is over: it is in its round's branch, or its own PR waits for the
        /// owner.
        fn through(&mut self, number: u64) {
            self.busy.retain(|on| on.number != number);
            self.through.insert(number);
            let found = self.read.issues.iter_mut();
            let issue = found.into_iter().find(|on| on.number == number).unwrap();
            let lands = issue.target != "main";
            let pr = PullRequest {
                head_branch: format!("issue/{number}"),
                base_branch: issue.target.clone(),
                state: if lands {
                    PrState::Merged
                } else {
                    PrState::Open
                },
                ..green_pr(number + 500)
            };
            issue.landed = lands;
            issue.assignees = vec![OWNER.to_owned()];
            issue.pull_requests = vec![pr.clone()];
            self.read.prs.push(pr);
            let mut steps = world(Vec::new()).passed(number).steps;
            let step = steps.remove(&number).unwrap().remove(0);
            self.log.insert(number, step);
        }

        /// Everything that runs and starts without the owner.
        fn run(&mut self) {
            for on in self.busy.clone() {
                self.through(on.number);
            }
            while let Some(number) = self.next() {
                assert!(self.taken.insert(number), "#{number} is taken twice");
                self.through(number);
            }
        }

        fn close(&mut self, number: u64) {
            self.read.issues.retain(|issue| issue.number != number);
            let relations = self.read.issues.iter_mut();
            for relation in relations.flat_map(|issue| &mut issue.blocked_by) {
                relation.open &= relation.number != number;
            }
        }

        /// The same once the owner dealt with what the issues in `waiting` wait for.
        fn run_with_the_owner(&mut self, waiting: &BTreeSet<u64>) {
            loop {
                self.run();
                let left = self.read.issues.iter();
                let left = left.filter(|issue| {
                    waiting.contains(&issue.number) && !self.through.contains(&issue.number)
                });
                let blockers = left.flat_map(|issue| &issue.blocked_by);
                let blockers = blockers.filter(|blocker| blocker.open);
                let mut blockers = blockers
                    .map(|blocker| blocker.number)
                    .filter(|number| !waiting.contains(number) || self.through.contains(number));
                let Some(number) = blockers.next() else {
                    return;
                };
                self.close(number);
            }
        }
    }

    #[test]
    fn what_the_view_says_of_an_issue_is_what_the_driver_does() {
        let mut dice = Dice(7);
        let mut seen: BTreeMap<String, u32> = BTreeMap::new();
        for round in 0..2_000 {
            let world = any_world(&mut dice);
            let state = world.state();
            let project = project(&state, &world.about());
            let of_milestones = project.milestones.iter().flat_map(|on| &on.issues);
            let rows: Vec<&IssueRow> = of_milestones.chain(&project.loose).collect();
            let waiting: BTreeSet<u64> = rows
                .iter()
                .filter(|row| matches!(row.status, Status::Next | Status::Waiting))
                .map(|row| row.number)
                .collect();
            let resumes = |number: u64| state.to_resume.contains(&number);

            let mut play = Play::of(&state);
            play.run();
            let mut later = Play::of(&state);
            later.run_with_the_owner(&waiting);
            for row in &rows {
                let number = row.number;
                // For whoever breaks a rule: all there is to see what went another way.
                let name = || {
                    let of = |row: &&IssueRow| {
                        let issue = state.issue(row.number).unwrap();
                        let after: Vec<u64> = issue.blocked_by.iter().map(|on| on.number).collect();
                        let (status, reason) = says(row);
                        format!(
                            "#{} {status:?} {reason:?} {:?} {:?} after {after:?}",
                            row.number, issue.milestone, issue.labels
                        )
                    };
                    let rows: Vec<String> = rows.iter().map(of).collect();
                    let on: Vec<&Entry> = state.kept.on().collect();
                    let (now, later) = (&play.taken, &later.taken);
                    format!(
                        "#{number} in world {round}, on: {on:?}\n{}\nnow {now:?}, later {later:?}",
                        rows.join("\n")
                    )
                };
                *seen.entry(format!("{:?}", row.status)).or_default() += 1;
                let now = play.taken.contains(&number);
                let ever = later.taken.contains(&number);
                match row.status {
                    Status::Next if resumes(number) => assert!(!now, "{}", name()),
                    Status::Next => assert!(now, "{}", name()),
                    Status::Waiting => assert!(ever, "{}", name()),
                    _ => assert!(!now && !ever, "{}", name()),
                }
            }

            // What a milestone says can run is what runs once it is on.
            for milestone in &project.milestones {
                let title = &milestone.title;
                let entry = Entry::Milestone(title.clone());
                let mut on = world.clone();
                let kept = &mut on.state.kept;
                kept.entries.retain(|switch| switch.entry != entry);
                kept.entries.push(Switch {
                    entry: entry.clone(),
                    on: true,
                });
                if kept.round(title).is_none() {
                    let branch = format!("milestone/new-{}", title.len());
                    kept.rounds.push(Round::new(title, &branch, NOW));
                    on.read.branches.insert(branch, level("n0"));
                }
                let state = on.state();
                let mut play = Play::of(&state);
                let of_entry: BTreeSet<u64> = play
                    .scene()
                    .issues_of(&entry)
                    .map(|issue| issue.number)
                    .collect();
                play.run();
                let runs = play.taken.intersection(&of_entry).count();
                assert_eq!(
                    milestone.can_run,
                    number(runs),
                    "world {round}, {title}: {:?}",
                    can_run(&Play::of(&state).scene(), &entry)
                );
            }
        }
        // The worlds have every status in them, and not just now and then.
        for status in [
            "Working", "Question", "Failed", "Look", "Ready", "Next", "Waiting", "Idle",
            "Decision", "Skipped", "Landed",
        ] {
            let times = seen.get(status).copied().unwrap_or_default();
            assert!(times > 50, "{status}: {times}");
        }
    }
}
