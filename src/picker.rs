//! Picks what the driver does next: an issue the owner let go on first, then a new one, over
//! everything that is switched on; and says when a round's own work is due, and what speaks
//! against starting a round. Pure functions of what GitHub and the run log say, with no I/O.
//!
//! [`held`] is the one place that knows why an issue does not start now. The window shows its
//! answer, so what the owner reads and what the driver does agree.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::fmt;

use crate::github::{CiStatus, Issue, MergeState, Milestone, PrState, PullRequest, Snapshot};
use crate::landing::{self, Landing};
use crate::model::Step;
use crate::state::{Entry, ItemKind, Kept, Round, Switch, entry_of};
use crate::store::{Outcome, StepRecord};

/// Label of an issue that waits for the owner's answer; it is never picked.
pub const NEEDS_DESIGN: &str = "needs-design";
/// Label of an issue that is not planned work yet; it is never picked.
pub const IDEA: &str = "idea";
/// What the label of a part of the project begins with. Two issues of one part would change the
/// same files.
const AREA: &str = "area/";
/// How the text of an issue begins that is not written out yet.
const OUTLINE: &str = "Outline ·";
/// How the paragraph of a milestone's description begins that says what has to be done before it.
const WAITS_FOR: &str = "Waits for:";
/// How the one begins that says in which order its issues go.
const ORDER: &str = "Order:";
/// How many sentences the owner is shown before a milestone runs.
const MOST_SAID: usize = 8;

/// The newest step of each issue in the run log that still counts, by issue number.
pub type LastSteps = HashMap<u64, StepRecord>;

/// An issue the driver is on now, or a round's own work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Busy {
    pub number: u64,
    /// What it was taken for.
    pub entry: Entry,
    /// It is the own work of the entry's round.
    pub own: bool,
    /// Only its landing is left.
    pub landing: bool,
    /// Only the owner's talk with its session keeps the driver off it.
    pub talking: bool,
}

/// What the rules look at.
#[derive(Debug, Clone, Copy)]
pub struct Scene<'a> {
    pub snapshot: &'a Snapshot,
    pub kept: &'a Kept,
    /// The owner's login.
    pub owner: &'a str,
    pub log: &'a LastSteps,
    pub busy: &'a [Busy],
}

/// Why an issue does not start now. As text it is a short sentence for the owner, without a full
/// stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    /// The driver is on it.
    Busy,
    /// It is in its round's branch.
    Landed,
    /// Written by someone else; `None` for a deleted account.
    NotByOwner(Option<String>),
    Idea,
    /// The owner has to answer or decide something first.
    NeedsDesign,
    Assigned(Vec<String>),
    /// Its text is only an outline.
    Outline,
    /// It has an open PR that afterhours did not make.
    Pr(u64),
    /// These issues of other repositories are open, as `owner/name#7`.
    BlockedElsewhere(Vec<String>),
    /// These issues are open and not in the branch it starts from.
    Blocked(Vec<u64>),
    /// This one, which runs, changes the same part of the project.
    SameArea(u64),
    /// This one, which runs, has the PR that closes both.
    SharedPr(u64),
}

impl fmt::Display for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("Runs now"),
            Self::Landed => f.write_str("In the milestone's branch"),
            Self::NotByOwner(_) => f.write_str("Written by someone else"),
            Self::Idea => f.write_str("Only an idea so far"),
            Self::NeedsDesign => f.write_str("Waits for your decision"),
            Self::Assigned(logins) => write!(f, "Assigned to {}", logins.join(", ")),
            Self::Outline => f.write_str("Not written out yet"),
            Self::Pr(pr) => write!(f, "Has PR #{pr} already"),
            Self::BlockedElsewhere(blockers) => write!(f, "Waits for {}", blockers.join(", ")),
            Self::Blocked(blockers) => write!(f, "Waits for {}", listed(blockers)),
            Self::SameArea(other) => write!(f, "Waits for #{other}, same area"),
            Self::SharedPr(other) => write!(f, "Waits for #{other}, same PR"),
        }
    }
}

/// What the driver does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice<'a> {
    /// Start this issue, or go on with one that has no PR yet.
    Start(&'a Issue),
    /// Go on with an issue whose PR the owner handed back, at this step.
    Continue { issue: &'a Issue, step: Step },
    /// Nothing can start.
    Idle,
}

/// What to do next, over all entries that are on, except those whose round is `closed` to new
/// work.
///
/// An issue the owner handed back comes first: it finishes work that is already there. A new
/// one comes from the entry with the fewest issues running, so milestones run side by side
/// before one gets a second place; among equals the one switched on first goes first.
pub fn choose<'a>(scene: &Scene<'a>, closed: &BTreeSet<String>) -> Choice<'a> {
    let is_open = |entry: &&Entry| match entry {
        Entry::Milestone(title) => !closed.contains(title),
        Entry::Issue(_) => true,
    };
    let mut order: Vec<&Entry> = scene.kept.on().filter(is_open).collect();
    // Stable: equals stay in the order they were switched on.
    let running = |on: &&Busy, entry: &Entry| on.entry == *entry && !on.talking;
    order.sort_by_key(|entry| scene.busy.iter().filter(|on| running(on, entry)).count());

    let mut back = None;
    let mut fresh = None;
    for entry in order {
        let mut ready: Vec<(&Issue, Option<Step>)> = Vec::new();
        for issue in scene.issues_of(entry) {
            match (back_at(issue, scene), held(issue, scene)) {
                (Some(step), _) if clash(issue, scene).is_none() => ready.push((issue, Some(step))),
                (None, None) => ready.push((issue, None)),
                _ => {}
            }
        }
        // The one that blocks the most open issues first, then the lowest number.
        ready.sort_by_key(|(issue, _)| (Reverse(open_blocked_count(issue)), issue.number));
        for (issue, step) in ready {
            match step {
                Some(step) => back.get_or_insert(Choice::Continue { issue, step }),
                None if scene.log.contains_key(&issue.number) => {
                    back.get_or_insert(Choice::Start(issue))
                }
                None => fresh.get_or_insert(Choice::Start(issue)),
            };
        }
    }
    back.or(fresh).unwrap_or(Choice::Idle)
}

impl<'a> Scene<'a> {
    /// The open issues that are taken for this entry.
    pub fn issues_of(&self, entry: &Entry) -> impl Iterator<Item = &'a Issue> {
        let singles = self.kept.singles();
        let mut issues = self.snapshot.issues.iter();
        let entry = entry.clone();
        std::iter::from_fn(move || issues.find(|issue| entry_of(issue, &singles) == entry))
    }

    fn issue(&self, number: u64) -> Option<&'a Issue> {
        self.snapshot.issue(number)
    }

    fn is_busy(&self, number: u64) -> bool {
        self.busy.iter().any(|on| on.number == number)
    }
}

/// Why the driver does not start `issue` now, whether its entry is on or not; `None` when it
/// could. What the owner can change comes before what passes by itself.
pub fn held(issue: &Issue, scene: &Scene) -> Option<Held> {
    if issue.landed {
        return Some(Held::Landed);
    }
    if scene.is_busy(issue.number) {
        return Some(Held::Busy);
    }
    if !by(issue.author.as_deref(), scene.owner) {
        return Some(Held::NotByOwner(issue.author.clone()));
    }
    if issue.has_label(IDEA) {
        return Some(Held::Idea);
    }
    if issue.has_label(NEEDS_DESIGN) {
        return Some(Held::NeedsDesign);
    }
    if !issue.assignees.is_empty() {
        return Some(Held::Assigned(issue.assignees.clone()));
    }
    if let Some(pr) = open_pr(issue) {
        return Some(Held::Pr(pr.number));
    }
    if is_outline(issue) {
        return Some(Held::Outline);
    }
    if !issue.blocked_elsewhere.is_empty() {
        return Some(Held::BlockedElsewhere(issue.blocked_elsewhere.clone()));
    }
    let blockers = open_blockers(issue, scene.snapshot);
    if !blockers.is_empty() {
        return Some(Held::Blocked(blockers));
    }
    clash(issue, scene)
}

/// Why an open issue is not in its round's branch yet, as a short text for the round's PR: what
/// became of its last run, else what holds it.
pub fn left_out(issue: &Issue, scene: &Scene) -> String {
    let item = |kind| scene.kept.item(issue.number, kind);
    if item(ItemKind::Question).is_some() {
        return "Waits for your answer".to_owned();
    }
    let ended = [ItemKind::Failed, ItemKind::Look, ItemKind::Stopped];
    if let Some(item) = ended.into_iter().find_map(item) {
        return item.reason.clone();
    }
    held(issue, scene).map_or_else(|| "Not started yet".to_owned(), |held| held.to_string())
}

/// The running issue that must be through before this one goes on, new or not.
pub fn clash(issue: &Issue, scene: &Scene) -> Option<Held> {
    if scene.is_busy(issue.number) {
        return Some(Held::Busy);
    }
    let running = scene.busy.iter().filter(|on| !on.own);
    let others = running.filter_map(|on| Some((on, scene.issue(on.number)?)));
    for (on, other) in others {
        if shares_open_pr(issue, other) {
            return Some(Held::SharedPr(on.number));
        }
        if !on.talking && shares_area(issue, other) {
            return Some(Held::SameArea(on.number));
        }
    }
    None
}

/// Whether both change the same part of the project.
fn shares_area(a: &Issue, b: &Issue) -> bool {
    let area = |label: &&String| {
        let start = label.get(..AREA.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(AREA))
    };
    a.labels.iter().filter(area).any(|label| b.has_label(label))
}

fn shares_open_pr(a: &Issue, b: &Issue) -> bool {
    let own = open_pr(a).map(|pr| pr.number);
    own.is_some() && own == open_pr(b).map(|pr| pr.number)
}

/// Whether the issue's text is only an outline: nobody wrote it out yet.
pub fn is_outline(issue: &Issue) -> bool {
    let mut lines = issue.body.lines().map(str::trim);
    let first = lines.find(|line| !line.is_empty());
    first.is_some_and(|line| line.starts_with(OUTLINE))
}

/// The open issues that block this one and are not in the branch it starts from. One that
/// landed in the round of another milestone is not there: it still blocks.
fn open_blockers(issue: &Issue, snapshot: &Snapshot) -> Vec<u64> {
    let there = |number: u64| {
        let blocker = snapshot.issue(number);
        blocker.is_some_and(|blocker| {
            blocker.landed && landed_in(blocker).is_some_and(|branch| branch == issue.target)
        })
    };
    let open = issue.blocked_by.iter().filter(|blocker| blocker.open);
    let mut blockers: Vec<u64> = open
        .map(|blocker| blocker.number)
        .filter(|number| !there(*number))
        .collect();
    blockers.sort_unstable();
    blockers
}

/// The open blockers of an issue that nothing switched on: a wait for them has no end. One that
/// is in its round's branch already only waits for the owner's merge.
pub fn blockers_off(issue: &Issue, scene: &Scene) -> Vec<u64> {
    let kept = scene.kept;
    let mut blockers = open_blockers(issue, scene.snapshot);
    blockers.retain(|number| {
        let blocker = scene.snapshot.issue(*number);
        !blocker.is_some_and(|on| on.landed || kept.is_on(&kept.entry_of(on)))
    });
    blockers
}

/// The branch a landed issue is in.
fn landed_in(issue: &Issue) -> Option<&str> {
    let merged = |pr: &&PullRequest| pr.state == PrState::Merged;
    let mut prs = issue.pull_requests.iter().rev();
    prs.find(merged).map(|pr| pr.base_branch.as_str())
}

/// Where an issue with an open PR goes on once the owner handed it back by unassigning it (and
/// removing `needs-design`), or `None` when they have not. The driver keeps every issue it
/// works on assigned, so an unassigned one with a PR from an earlier run is the owner's doing.
/// Its blockers do not matter: the PR is there already.
///
/// See [`step_back`] for the step.
pub fn back_at(issue: &Issue, scene: &Scene) -> Option<Step> {
    let last = scene.log.get(&issue.number)?;
    let handed_back = issue.open
        && !issue.landed
        && issue.assignees.is_empty()
        && !issue.has_label(NEEDS_DESIGN)
        && !issue.has_label(IDEA)
        && by(issue.author.as_deref(), scene.owner)
        && open_pr(issue).is_some();
    handed_back.then(|| step_back(last))
}

/// The step an issue with an open PR goes on at when the owner hands it back after `last`. It
/// always begins with a session, because the owner may have commented on the PR and green CI
/// alone must not land over that: a stopped fix-ci session goes on, everything else begins with
/// the review, which takes up the owner's comments first.
pub fn step_back(last: &StepRecord) -> Step {
    match (last.step, last.outcome) {
        (Step::Ci, Some(Outcome::Killed) | None) if last.session_id.is_some() => Step::Ci,
        _ => Step::Review,
    }
}

/// The issue's open PR.
pub fn open_pr(issue: &Issue) -> Option<&PullRequest> {
    let mut prs = issue.pull_requests.iter();
    prs.find(|pr| pr.state == PrState::Open)
}

/// The issues of an entry that run, or could without the owner: now, or once others of the same
/// entry that can run themselves are through. Those that only wait for a place or for the same
/// part of the project count.
pub fn can_run(scene: &Scene, entry: &Entry) -> BTreeSet<u64> {
    let mut can = BTreeSet::new();
    let mut waiting = Vec::new();
    for issue in scene.issues_of(entry) {
        if back_at(issue, scene).is_some() || lands_by_itself(issue, scene) {
            can.insert(issue.number);
            continue;
        }
        match held(issue, scene) {
            None | Some(Held::SameArea(_) | Held::SharedPr(_)) => {
                can.insert(issue.number);
            }
            Some(Held::Busy) if !scene.busy.iter().any(|on| is_talk(on, issue)) => {
                can.insert(issue.number);
            }
            Some(Held::Blocked(blockers)) => waiting.push((issue.number, blockers)),
            _ => {}
        }
    }
    // What waits for one of these can run too, and so on.
    loop {
        let before = can.len();
        for (number, blockers) in &waiting {
            if blockers.iter().all(|blocker| can.contains(blocker)) {
                can.insert(*number);
            }
        }
        if can.len() == before {
            return can;
        }
    }
}

fn is_talk(on: &Busy, issue: &Issue) -> bool {
    on.talking && on.number == issue.number
}

/// Whether the driver still lands the issue's PR without the owner, outside its own run.
fn lands_by_itself(issue: &Issue, scene: &Scene) -> bool {
    let Some(pr) = open_pr(issue) else {
        return false;
    };
    // One that GitHub refused to land waits for the owner.
    let refused = scene.kept.item(issue.number, ItemKind::Failed).is_some();
    let gate = landing::gate_for(issue, pr, scene);
    !scene.is_busy(issue.number) && !refused && !matches!(gate, Landing::Look(_) | Landing::Wait(_))
}

/// How a round's own work begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    /// With a session.
    Finish,
    /// Only the gate and CI have to pass again: the driver brought the branch up to date, the
    /// checks turned red after the work was through, or the owner let a failed one of the two go
    /// on.
    Ci,
}

/// Whether an issue's work is in the round's branch.
pub fn has_landed(round: &Round, snapshot: &Snapshot) -> bool {
    let mut prs = snapshot.prs.iter();
    prs.any(|pr| pr.state == PrState::Merged && pr.base_branch == round.branch)
}

/// What is in a round's branch, and what of its milestone is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contents<'a> {
    /// The open issues whose work is in the branch, each with the PR that brought it there. Also
    /// those that are in another milestone by now: the round's merge takes their work along.
    pub landed: Vec<(&'a Issue, &'a PullRequest)>,
    /// The milestone's other open issues.
    pub open: Vec<&'a Issue>,
}

impl Contents<'_> {
    /// How much is there while an issue is missing; `None` once the round is complete. An idea
    /// is no planned work, so it is not missing.
    pub fn partial(&self) -> Option<Partial> {
        let missing = self.open.iter().filter(|issue| !issue.has_label(IDEA));
        let missing = missing.count();
        (missing > 0).then_some(Partial {
            landed: self.landed.len(),
            all: self.landed.len() + missing,
        })
    }
}

/// How many of a milestone's issues are in its round, as long as some are missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partial {
    pub landed: usize,
    pub all: usize,
}

impl fmt::Display for Partial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of {} issues", self.landed, self.all)
    }
}

impl Partial {
    /// The same as a short sentence for the owner, without a full stop.
    pub fn reason(&self) -> String {
        format!("{self} are in it")
    }
}

pub fn contents<'a>(round: &Round, snapshot: &'a Snapshot) -> Contents<'a> {
    let landed = |issue: &'a Issue| {
        let mut prs = issue.pull_requests.iter().rev();
        prs.find(|pr| pr.state == PrState::Merged && pr.base_branch == round.branch)
    };
    let mut contents = Contents {
        landed: Vec::new(),
        open: Vec::new(),
    };
    for issue in &snapshot.issues {
        match landed(issue) {
            Some(pr) => contents.landed.push((issue, pr)),
            None if issue.milestone.as_ref() == Some(&round.milestone) => contents.open.push(issue),
            None => {}
        }
    }
    contents
}

/// Whether the round's own work has something to do as soon as nothing of the round runs, and
/// how it begins. `conflict`: the default branch does not go into the round's branch by itself.
///
/// Not while the owner has to say something about it first: it asked, failed or was stopped.
pub fn own_work_due(round: &Round, scene: &Scene, conflict: bool) -> Option<Due> {
    let snapshot = scene.snapshot;
    let entry = Entry::Milestone(round.milestone.clone());
    if !round.is_open() || !scene.kept.is_on(&entry) {
        return None;
    }
    let pr = round.pr_in(snapshot);
    if let Some(pr) = pr
        && !round.changes_asked
    {
        let last = scene.log.get(&pr.number).and_then(|last| last.outcome);
        let ended = matches!(last, Some(Outcome::Failed | Outcome::Killed));
        if ended || pr.has_label(NEEDS_DESIGN) {
            return None;
        }
    }
    if !has_landed(round, snapshot) {
        return None;
    }
    let branch = snapshot.branches.get(&round.branch)?;
    if pr.is_none() && branch.ahead == 0 {
        // The default branch has all of it already: GitHub opens no PR without a commit.
        return None;
    }
    let conflicts = conflict || pr.is_some_and(|pr| pr.merge_state == MergeState::Dirty);
    if conflicts {
        return Some(Due::Finish);
    }
    if round.changes_asked {
        return Some(match repeats_its_step(round, scene) {
            true => Due::Ci,
            false => Due::Finish,
        });
    }
    let head = &branch.head;
    if round.finished_head.as_ref() == Some(head) {
        if !round.accepted && contents(round, snapshot).partial().is_some() {
            // It waits for more issues, or for the owner to take it as it is.
            return None;
        }
        let pr = pr?;
        // It was partial, and what was missing is gone: closed, or in no milestone any more. Where
        // GitHub has no drafts only the item says so.
        let was_partial = pr.draft || scene.kept.item(pr.number, ItemKind::Look).is_some();
        // A check that came late, or ran again.
        let red = pr.head_commit == *head && pr.ci == CiStatus::Failure;
        return (was_partial || red).then_some(Due::Ci);
    }
    if round.updated {
        return Some(Due::Ci);
    }
    can_run(scene, &entry).is_empty().then_some(Due::Finish)
}

/// Whether only the last step of a round's own work has to run again, now that the owner let it go
/// on: its gate or its CI failed, and they wrote nothing. What was wrong may lie outside the branch,
/// and a session would find nothing to do. One comes first all the same when the gate could not
/// even run, as over changes that nobody committed, when they talked to it since, or when an issue
/// landed since, whose work no finish session has seen.
fn repeats_its_step(round: &Round, scene: &Scene) -> bool {
    let snapshot = scene.snapshot;
    let last = round.pr_in(snapshot);
    let Some(last) = last.and_then(|pr| scene.log.get(&pr.number)) else {
        return false;
    };
    let ran = match last.step {
        Step::Gate => last.gate.as_ref().is_some_and(|run| run.took.is_some()),
        step => step == Step::Ci,
    };
    let failed = ran && last.outcome == Some(Outcome::Failed);
    let landed_since = snapshot.prs.iter().any(|pr| {
        let merged = pr.state == PrState::Merged && pr.base_branch == round.branch;
        merged && pr.merged_at.is_some_and(|at| at > last.started_at)
    });
    round.without_words && failed && last.talked_to.is_none() && !landed_since
}

/// What speaks against starting a round of the milestone, each a short sentence for the
/// owner without a full stop. `scene` need not have the milestone on.
///
/// The driver goes by GitHub's relations and labels alone. This also reads two paragraphs of the
/// description, only for the numbers and the milestones they name. That over-reports, so it is a
/// question for the owner and no rule.
pub fn against_running(milestone: &Milestone, scene: &Scene) -> Vec<String> {
    let entry = Entry::Milestone(milestone.title.clone());
    let mut kept = scene.kept.clone();
    switch_on(&mut kept, &entry);
    let scene = Scene {
        kept: &kept,
        ..*scene
    };
    let mut against = waits_without_end(&entry, &scene);
    for issue in scene.issues_of(&entry) {
        if is_outline(issue) && !issue.has_label(IDEA) {
            against.push(format!("#{} is not written out yet", issue.number));
        }
    }
    for issue in scene.issues_of(&entry) {
        let waiting = issue.blocking.iter().filter(|other| other.open);
        let waiting: Vec<u64> = waiting.map(|other| other.number).collect();
        if issue.has_label(NEEDS_DESIGN) && !waiting.is_empty() {
            let number = issue.number;
            let wait = wait_for(&waiting, "it");
            against.push(format!("#{number} needs a decision from you, and {wait}"));
        }
    }
    if let Some(text) = paragraph(&milestone.description, WAITS_FOR) {
        against.extend(still_open(&text, milestone, scene.snapshot));
    }
    if let Some(text) = paragraph(&milestone.description, ORDER) {
        against.extend(out_of_order(&text, &entry, &scene));
    }
    against
}

/// What [`against_running`] found, as the question before the milestone called `title` runs: a
/// line for each sentence, then how many more there are.
pub fn before_running(title: &str, against: &[String]) -> String {
    let mut lines = vec![format!("Before {} runs:", name_of(title))];
    let shown = against.iter().take(MOST_SAID);
    lines.extend(shown.map(|sentence| format!("{sentence}.")));
    if against.len() > MOST_SAID {
        lines.push(format!("And {} more.", against.len() - MOST_SAID));
    }
    lines.join("\n")
}

fn switch_on(kept: &mut Kept, entry: &Entry) {
    kept.entries.retain(|switch| switch.entry != *entry);
    kept.entries.push(Switch {
        entry: entry.clone(),
        on: true,
    });
}

/// The entry's issues that wait for one that nothing switched on, each with those of the entry
/// that wait for it in turn. An idea is no planned work: it counts only when others wait for it.
fn waits_without_end(entry: &Entry, scene: &Scene) -> Vec<String> {
    let mut found = Vec::new();
    for issue in scene.issues_of(entry) {
        let off = blockers_off(issue, scene);
        let behind = behind(issue, entry, scene);
        if off.is_empty() || (issue.has_label(IDEA) && behind.is_empty()) {
            continue;
        }
        let on = format!("#{}", issue.number);
        let are = if off.len() == 1 { "is" } else { "are" };
        let off = listed(&off);
        let mut text = format!("{on} waits for {off}, which {are} not switched on");
        if !behind.is_empty() {
            text = format!("{text}; {}", wait_for(&behind, &on));
        }
        found.push(text);
    }
    found
}

/// The entry's planned issues that wait for this one, directly or through others of the entry.
fn behind(issue: &Issue, entry: &Entry, scene: &Scene) -> Vec<u64> {
    let mut stuck = BTreeSet::from([issue.number]);
    loop {
        let before = stuck.len();
        for other in scene.issues_of(entry) {
            let blockers = open_blockers(other, scene.snapshot);
            if blockers.iter().any(|blocker| stuck.contains(blocker)) {
                stuck.insert(other.number);
            }
        }
        if stuck.len() == before {
            break;
        }
    }
    let others = scene.issues_of(entry).filter(|other| {
        other.number != issue.number && stuck.contains(&other.number) && !other.has_label(IDEA)
    });
    others.map(|other| other.number).collect()
}

/// What the text names that is not done: milestones with open issues, open PRs, and open issues
/// outside the milestone that no relation makes it wait for.
fn still_open(text: &str, milestone: &Milestone, snapshot: &Snapshot) -> Vec<String> {
    let mut found = Vec::new();
    for other in &snapshot.milestones {
        let name = name_of(&other.title);
        if other.number != milestone.number && other.open_issues > 0 && names(text, name) {
            let count = other.open_issues;
            let issues = if count == 1 { "issue" } else { "issues" };
            found.push(format!(
                "Its description waits for {name}, which has {count} open {issues}"
            ));
        }
    }
    let inside = |issue: &&Issue| issue.milestone.as_ref() == Some(&milestone.title);
    for number in numbers(text) {
        let pr = snapshot.pr(number);
        if pr.is_some_and(|pr| pr.state == PrState::Open) {
            found.push(format!(
                "Its description waits for PR #{number}, which is still open"
            ));
        }
        let outside = snapshot.issue(number).filter(|issue| !inside(issue));
        let blocks = |issue: &Issue| issue.blocked_by.iter().any(|on| on.number == number);
        if outside.is_some() && !snapshot.issues.iter().filter(inside).any(blocks) {
            found.push(format!(
                "Its description waits for #{number}, which is open and blocks none of its issues"
            ));
        }
    }
    found
}

/// The issues the driver would start before one that the text names earlier.
fn out_of_order(text: &str, entry: &Entry, scene: &Scene) -> Vec<String> {
    let order = order_alone(entry, scene);
    let starts = |number: &u64| order.iter().position(|on| on == number);
    let mut named = numbers(text);
    named.retain(|number| order.contains(number));
    let mut found = Vec::new();
    for (index, number) in named.iter().enumerate() {
        let mut earlier = named[..index].iter();
        if let Some(first) = earlier.find(|first| starts(number) < starts(first)) {
            found.push(format!(
                "Order names #{first} before #{number}, but nothing makes #{number} wait: \
                 #{number} would start first"
            ));
        }
    }
    found
}

/// The entry's issues in the order the driver takes them with nothing else on, one at a time and
/// each landed before the next starts. Those that cannot run are not in it.
fn order_alone(entry: &Entry, scene: &Scene) -> Vec<u64> {
    let mut kept = scene.kept.clone();
    // Not removed: an issue that goes by itself is none of its milestone's.
    kept.entries.iter_mut().for_each(|switch| switch.on = false);
    switch_on(&mut kept, entry);
    let mut snapshot = scene.snapshot.clone();
    let mut order = Vec::new();
    loop {
        let scene = Scene {
            snapshot: &snapshot,
            kept: &kept,
            busy: &[],
            ..*scene
        };
        let next = match choose(&scene, &BTreeSet::new()) {
            Choice::Start(issue) | Choice::Continue { issue, .. } => issue.number,
            Choice::Idle => return order,
        };
        order.push(next);
        for issue in &mut snapshot.issues {
            issue.landed |= issue.number == next;
            issue.blocked_by.retain(|blocker| blocker.number != next);
        }
    }
}

/// The paragraph of a description that begins with `name`, in any case and maybe in bold or as a
/// heading, up to the next empty line.
fn paragraph(text: &str, name: &str) -> Option<String> {
    let begins = |line: &&str| {
        let line = line.trim_start_matches(['*', '_', '#', ' ']);
        let start = line.get(..name.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(name))
    };
    let lines = text.lines().skip_while(|line| !begins(line));
    let lines: Vec<&str> = lines.take_while(|line| !line.trim().is_empty()).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The numbers the text names as `#7`, each once, in the order it first names them. `o/r#7` is an
/// issue of another repository.
fn numbers(text: &str) -> Vec<u64> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices('#') {
        let rest = &text[at + 1..];
        let end = rest.find(|c: char| !c.is_ascii_digit());
        let digits = &rest[..end.unwrap_or(rest.len())];
        let Ok(number) = digits.parse() else {
            continue;
        };
        if stands_alone(text, at, at + 1 + digits.len()) && !found.contains(&number) {
            found.push(number);
        }
    }
    found
}

/// Whether the text has `name` as a word of its own: `M57's` names M57, `M570` does not.
fn names(text: &str, name: &str) -> bool {
    let mut places = text.match_indices(name);
    places.any(|(at, _)| stands_alone(text, at, at + name.len()))
}

/// Whether no letter, digit or underscore stands directly before or after this part of the text.
fn stands_alone(text: &str, start: usize, end: usize) -> bool {
    let goes_on = |c: char| c.is_alphanumeric() || c == '_';
    !text[..start].ends_with(goes_on) && !text[end..].starts_with(goes_on)
}

/// The code a title begins with, such as `M54`, and what follows it: one to three capitals and a
/// number.
pub fn code_of(title: &str) -> Option<(&str, &str)> {
    let letters = title.chars().take_while(char::is_ascii_uppercase).count();
    let digits = title.chars().skip(letters);
    let digits = digits.take_while(char::is_ascii_digit).count();
    let (code, rest) = title.split_at(letters + digits);
    let ends = !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_');
    ((1..=3).contains(&letters) && digits > 0 && ends).then_some((code, rest))
}

/// What a sentence calls a milestone: its code, else its whole title.
fn name_of(title: &str) -> &str {
    let title = title.trim();
    code_of(title).map_or(title, |(code, _)| code)
}

/// `#1, #2`.
fn listed(numbers: &[u64]) -> String {
    let numbers: Vec<String> = numbers.iter().map(|number| format!("#{number}")).collect();
    numbers.join(", ")
}

/// `#1 waits for it`, `#1, #2 wait for it`.
fn wait_for(waiting: &[u64], on: &str) -> String {
    let wait = if waiting.len() == 1 { "waits" } else { "wait" };
    format!("{} {wait} for {on}", listed(waiting))
}

fn by(author: Option<&str>, owner: &str) -> bool {
    // GitHub logins are case-insensitive.
    author.is_some_and(|author| author.eq_ignore_ascii_case(owner))
}

/// How many open issues wait for this one: what blocks the most is taken first.
pub(crate) fn open_blocked_count(issue: &Issue) -> usize {
    issue.blocking.iter().filter(|other| other.open).count()
}

/// Distinct logins other than the owner's among `authors`, in order.
pub(crate) fn others<'a>(
    authors: impl IntoIterator<Item = &'a String>,
    owner: &str,
) -> Vec<&'a str> {
    let mut others: Vec<&str> = Vec::new();
    for login in authors {
        let known = |seen: &&str| seen.eq_ignore_ascii_case(login);
        if !login.eq_ignore_ascii_case(owner) && !others.iter().any(known) {
            others.push(login);
        }
    }
    others
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::Relation;
    use crate::github::fake::{green_pr, issue, level, snapshot};
    use crate::state::Item;
    use crate::store::GateRun;

    const OWNER: &str = "owner";
    const ROUND: &str = "milestone/m1";

    fn milestone(title: &str) -> Entry {
        Entry::Milestone(title.to_owned())
    }

    fn open(number: u64) -> Relation {
        Relation { number, open: true }
    }

    fn closed(number: u64) -> Relation {
        Relation {
            number,
            open: false,
        }
    }

    /// What the rules look at, owned.
    struct World {
        snapshot: Snapshot,
        kept: Kept,
        log: LastSteps,
        busy: Vec<Busy>,
    }

    /// These issues, with M1 on and its round open.
    fn world(issues: Vec<Issue>) -> World {
        let mut prs: Vec<PullRequest> = Vec::new();
        for pr in issues.iter().flat_map(|issue| &issue.pull_requests) {
            if !prs.iter().any(|known| known.number == pr.number) {
                prs.push(pr.clone());
            }
        }
        let mut read = snapshot(issues, prs);
        read.branches.insert(ROUND.to_owned(), level("r0"));
        World {
            snapshot: read,
            kept: Kept {
                entries: vec![Switch {
                    entry: milestone("M1"),
                    on: true,
                }],
                rounds: vec![Round::new("M1", ROUND, 10)],
                ..Kept::default()
            },
            log: LastSteps::new(),
            busy: Vec::new(),
        }
    }

    impl World {
        fn turn_on(mut self, entry: Entry) -> Self {
            self.kept.entries.push(Switch { entry, on: true });
            self
        }

        fn ran(mut self, issue: u64, step: Step, outcome: Option<Outcome>) -> Self {
            self.log.insert(issue, step_of(issue, step, outcome));
            self
        }

        fn busy(mut self, busy: Busy) -> Self {
            self.busy.push(busy);
            self
        }

        fn scene(&self) -> Scene<'_> {
            Scene {
                snapshot: &self.snapshot,
                kept: &self.kept,
                owner: OWNER,
                log: &self.log,
                busy: &self.busy,
            }
        }

        fn issue(&self, number: u64) -> &Issue {
            self.snapshot.issue(number).unwrap()
        }

        fn held(&self, number: u64) -> Option<Held> {
            held(self.issue(number), &self.scene())
        }

        /// The number of the issue that starts or goes on next.
        fn next(&self) -> Option<u64> {
            self.next_but(&[])
        }

        /// The same with these milestones closed to new work.
        fn next_but(&self, closed: &[&str]) -> Option<u64> {
            let closed = closed.iter().map(|title| (*title).to_owned()).collect();
            match choose(&self.scene(), &closed) {
                Choice::Start(issue) | Choice::Continue { issue, .. } => Some(issue.number),
                Choice::Idle => None,
            }
        }

        fn due(&self) -> Option<Due> {
            own_work_due(&self.kept.rounds[0], &self.scene(), false)
        }
    }

    fn step_of(issue: u64, step: Step, outcome: Option<Outcome>) -> StepRecord {
        StepRecord {
            id: 1,
            issue,
            step,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: Some(format!("issue/{issue}")),
            started_at: 20,
            ended_at: None,
            outcome,
            talked_to: None,
            gate: None,
        }
    }

    fn on(number: u64, entry: Entry) -> Busy {
        Busy {
            number,
            entry,
            own: false,
            landing: false,
            talking: false,
        }
    }

    fn talk(number: u64, entry: Entry) -> Busy {
        Busy {
            talking: true,
            ..on(number, entry)
        }
    }

    fn of(number: u64, milestone: &str) -> Issue {
        Issue {
            milestone: Some(milestone.to_owned()),
            ..issue(number, OWNER)
        }
    }

    fn with(number: u64, change: impl FnOnce(&mut Issue)) -> Issue {
        let mut issue = issue(number, OWNER);
        change(&mut issue);
        issue
    }

    fn labelled(number: u64, label: &str) -> Issue {
        with(number, |issue| issue.labels = vec![label.to_owned()])
    }

    /// An issue whose PR into the round is open, unassigned.
    fn with_pr(number: u64) -> Issue {
        with(number, |issue| {
            issue.target = ROUND.to_owned();
            issue.pull_requests = vec![PullRequest {
                base_branch: ROUND.to_owned(),
                head_branch: format!("issue/{number}"),
                ..green_pr(number + 100)
            }];
        })
    }

    /// An issue whose PR merged into `branch`, still open.
    fn landed(number: u64, branch: &str) -> Issue {
        let mut issue = with_pr(number);
        issue.landed = true;
        issue.assignees = vec![OWNER.to_owned()];
        issue.pull_requests[0].state = PrState::Merged;
        issue.pull_requests[0].base_branch = branch.to_owned();
        issue
    }

    fn why(issue: Issue) -> Option<Held> {
        let number = issue.number;
        world(vec![issue]).held(number)
    }

    // The ready rule: each condition alone.

    #[test]
    fn a_plain_open_issue_by_the_owner_is_ready() {
        assert_eq!(why(issue(1, OWNER)), None);
        assert_eq!(world(vec![issue(1, OWNER)]).next(), Some(1));
        assert_eq!(world(Vec::new()).next(), None);
        // GitHub logins are case-insensitive.
        assert_eq!(why(issue(1, "Owner")), None);
    }

    #[test]
    fn only_what_is_on_starts() {
        let elsewhere = with(2, |issue| issue.milestone = None);
        let world = world(vec![of(1, "M2"), elsewhere]);
        assert_eq!(world.next(), None);
        let world = world.turn_on(Entry::Issue(2));
        assert_eq!(world.next(), Some(2));
    }

    #[test]
    fn an_issue_waits_for_its_open_blockers() {
        let blocked = with(5, |issue| {
            issue.blocked_by = vec![open(4), closed(2), open(1)];
        });
        assert_eq!(why(blocked), Some(Held::Blocked(vec![1, 4])));
        let through = with(2, |issue| issue.blocked_by = vec![closed(1)]);
        assert_eq!(why(through), None);
    }

    #[test]
    fn an_issue_waits_for_an_open_blocker_in_another_repository() {
        let blocked = with(2, |issue| {
            issue.blocked_elsewhere = vec!["other/repo#12".to_owned()];
            issue.blocked_by = vec![open(1)];
        });
        // #12 is here too, and in the round's branch.
        let world = world(vec![issue(1, OWNER), blocked, landed(12, ROUND)]);
        let held = world.held(2).unwrap();
        assert_eq!(held.to_string(), "Waits for other/repo#12");
        assert_eq!(world.next(), Some(1));
        // Nothing that runs here lets it start, so the milestone's own work does not wait for it.
        let can = can_run(&world.scene(), &milestone("M1"));
        assert_eq!(can, BTreeSet::from([1]));
    }

    #[test]
    fn a_blocker_that_landed_in_the_same_round_blocks_no_longer() {
        let blocked = with(2, |issue| {
            issue.blocked_by = vec![open(1)];
            issue.target = ROUND.to_owned();
        });
        let world = world(vec![landed(1, ROUND), blocked]);
        assert_eq!(world.held(2), None);
        assert_eq!(world.next(), Some(2));
    }

    #[test]
    fn a_blocker_that_landed_in_another_milestones_round_still_blocks() {
        let blocked = with(2, |issue| {
            issue.blocked_by = vec![open(1)];
            issue.target = ROUND.to_owned();
        });
        let mut other = landed(1, "milestone/m2");
        other.milestone = Some("M2".to_owned());
        // Neither from this round's branch nor from the default one.
        let by_itself = with(3, |issue| issue.blocked_by = vec![open(1)]);
        let world = world(vec![other, blocked, by_itself]).turn_on(Entry::Issue(3));
        assert_eq!(world.held(2), Some(Held::Blocked(vec![1])));
        assert_eq!(world.held(3), Some(Held::Blocked(vec![1])));
        assert_eq!(world.next(), None);
    }

    #[test]
    fn what_the_owner_has_to_do_first_holds_an_issue() {
        let assigned = with(1, |issue| issue.assignees = vec!["alice".to_owned()]);
        assert_eq!(
            why(assigned),
            Some(Held::Assigned(vec!["alice".to_owned()]))
        );
        assert_eq!(why(labelled(1, "Needs-Design")), Some(Held::NeedsDesign));
        assert_eq!(why(labelled(1, "idea")), Some(Held::Idea));
        let alice = issue(1, "alice");
        assert_eq!(why(alice), Some(Held::NotByOwner(Some("alice".to_owned()))));
        let nobody = with(1, |issue| issue.author = None);
        assert_eq!(why(nobody), Some(Held::NotByOwner(None)));
    }

    #[test]
    fn an_issue_that_is_not_written_out_yet_does_not_start() {
        let outline = |body: &str| why(with(1, |issue| issue.body = body.to_owned()));
        assert_eq!(outline("Outline · details follow"), Some(Held::Outline));
        assert_eq!(outline("\r\n  Outline · x\r\nmore"), Some(Held::Outline));
        assert_eq!(outline("Goal\nOutline · of the parts"), None);
        assert_eq!(outline("Outline of the parts"), None);
    }

    #[test]
    fn an_issue_with_an_open_pr_that_afterhours_did_not_make_is_left_alone() {
        let world = world(vec![with_pr(1), issue(2, OWNER)]);
        assert_eq!(world.held(1), Some(Held::Pr(101)));
        assert_eq!(world.next(), Some(2));
    }

    #[test]
    fn an_issue_that_landed_is_not_taken_again() {
        let mut issue = landed(1, ROUND);
        issue.assignees.clear();
        assert_eq!(why(issue), Some(Held::Landed));
    }

    // Two issues at once.

    #[test]
    fn two_issues_of_one_area_never_run_at_once() {
        let mut both = labelled(1, "area/physics");
        both.labels.push("area/render".to_owned());
        let issues = vec![
            both,
            labelled(2, "Area/Physics"),
            labelled(3, "area/audio"),
            labelled(4, "physics"),
        ];
        let world = world(issues).busy(on(1, milestone("M1")));
        assert_eq!(world.held(1), Some(Held::Busy));
        assert_eq!(world.held(2), Some(Held::SameArea(1)));
        assert_eq!(world.next(), Some(3), "the next one that can");
        assert_eq!(world.held(4), None, "only area/ names a part");
    }

    #[test]
    fn one_area_also_counts_across_milestones_but_not_for_a_talk() {
        let mut other = labelled(1, "area/physics");
        other.milestone = Some("M2".to_owned());
        let issues = vec![other, labelled(2, "area/physics")];
        let running = world(issues.clone()).busy(on(1, milestone("M2")));
        assert_eq!(running.held(2), Some(Held::SameArea(1)));
        let talks = world(issues).busy(talk(1, milestone("M2")));
        assert_eq!(talks.held(2), None);
        assert_eq!(talks.held(1), Some(Held::Busy));
    }

    #[test]
    fn an_issue_whose_pr_belongs_to_a_running_issue_too_is_left_alone() {
        let mut twin = with_pr(2);
        twin.pull_requests = with_pr(1).pull_requests;
        let world = world(vec![with_pr(1), twin])
            .ran(1, Step::Review, None)
            .ran(2, Step::Ci, Some(Outcome::Failed))
            .busy(on(1, milestone("M1")));
        assert_eq!(world.next(), None);
        assert_eq!(
            clash(world.issue(2), &world.scene()),
            Some(Held::SharedPr(1))
        );
    }

    // The order.

    #[test]
    fn the_issue_blocking_the_most_open_issues_comes_first() {
        let blocks_one = with(1, |issue| issue.blocking = vec![open(10)]);
        let blocks_two = with(2, |issue| issue.blocking = vec![open(10), open(11)]);
        // Closed issues it blocks do not count.
        let blocks_closed = with(3, |issue| {
            issue.blocking = vec![closed(10), closed(11), closed(12)];
        });
        let world = world(vec![blocks_one, blocks_two, blocks_closed]);
        assert_eq!(world.next(), Some(2));
    }

    #[test]
    fn equal_blockers_go_by_the_lowest_number() {
        assert_eq!(
            world(vec![issue(7, OWNER), issue(4, OWNER)]).next(),
            Some(4)
        );
    }

    #[test]
    fn milestones_run_side_by_side_before_one_gets_a_second_place() {
        let both = || {
            let issues = vec![of(1, "M2"), of(2, "M1"), of(3, "M1")];
            world(issues).turn_on(milestone("M2"))
        };
        assert_eq!(both().next(), Some(2), "the one that was on first");
        let one = both().busy(on(2, milestone("M1")));
        assert_eq!(one.next(), Some(1));
        let two = both()
            .busy(on(2, milestone("M1")))
            .busy(on(1, milestone("M2")));
        assert_eq!(two.next(), Some(3));
        assert_eq!(two.next_but(&["M1"]), None, "its own work is due");
        // A talk needs no turn.
        let talks = both().busy(talk(2, milestone("M1")));
        assert_eq!(talks.next(), Some(3));
    }

    #[test]
    fn an_issue_handed_back_anywhere_comes_before_new_ones() {
        let world = world(vec![of(1, "M1"), of(2, "M2")])
            .turn_on(milestone("M2"))
            .ran(2, Step::Implement, Some(Outcome::Stopped));
        assert_eq!(world.next(), Some(2));
    }

    // Issues the owner let go on.

    #[test]
    fn a_handed_back_issue_goes_on_where_it_was() {
        for (step, outcome, back) in [
            (Step::Review, Some(Outcome::Killed), Step::Review),
            (Step::Review, Some(Outcome::Failed), Step::Review),
            (Step::Review, None, Step::Review),
            // CI alone would not see what the owner wrote on the PR.
            (Step::Review, Some(Outcome::Done), Step::Review),
            (Step::Ci, Some(Outcome::Killed), Step::Review),
            (Step::Ci, Some(Outcome::Failed), Step::Review),
            (Step::Ci, None, Step::Review),
            (Step::Ci, Some(Outcome::Done), Step::Review),
            (Step::Implement, Some(Outcome::Done), Step::Review),
            (Step::Implement, Some(Outcome::Killed), Step::Review),
        ] {
            // Ahead of a new issue.
            let world = world(vec![issue(9, OWNER), with_pr(10)]).ran(10, step, outcome);
            let expected = Choice::Continue {
                issue: world.issue(10),
                step: back,
            };
            let choice = choose(&world.scene(), &BTreeSet::new());
            assert_eq!(choice, expected, "{step:?} {outcome:?}");
        }
    }

    #[test]
    fn only_a_stopped_fix_ci_session_goes_on_at_ci() {
        for (outcome, back) in [
            (Some(Outcome::Killed), Step::Ci),
            (None, Step::Ci),
            (Some(Outcome::Failed), Step::Review),
            (Some(Outcome::Done), Step::Review),
        ] {
            let mut last = step_of(1, Step::Ci, outcome);
            last.session_id = Some("s-fix".to_owned());
            assert_eq!(step_back(&last), back, "{outcome:?}");
        }
    }

    #[test]
    fn an_issue_is_not_handed_back_while_it_is_the_owners() {
        let back = |issue: Issue| {
            let world = world(vec![issue]).ran(1, Step::Review, Some(Outcome::Killed));
            back_at(world.issue(1), &world.scene())
        };
        assert_eq!(back(with_pr(1)), Some(Step::Review));
        for change in [
            (|issue| issue.assignees = vec![OWNER.to_owned()]) as fn(&mut Issue),
            |issue| issue.labels = vec![NEEDS_DESIGN.to_owned()],
            |issue| issue.landed = true,
            |issue| issue.pull_requests.clear(),
        ] {
            let mut issue = with_pr(1);
            change(&mut issue);
            assert_eq!(back(issue.clone()), None, "{issue:?}");
        }
        let unknown = world(vec![with_pr(1)]);
        assert_eq!(back_at(unknown.issue(1), &unknown.scene()), None);
    }

    // A round's own work.

    /// The round has #1 in it; `rest` are its other issues.
    fn round_with(rest: Vec<Issue>) -> World {
        let mut issues = vec![landed(1, ROUND)];
        issues.extend(rest);
        let mut world = world(issues);
        let branch = world.snapshot.branches.get_mut(ROUND).unwrap();
        branch.ahead = 1;
        world
    }

    fn round_pr(change: impl FnOnce(&mut PullRequest)) -> PullRequest {
        let mut pr = PullRequest {
            head_branch: ROUND.to_owned(),
            head_commit: "r0".to_owned(),
            draft: true,
            ..green_pr(50)
        };
        change(&mut pr);
        pr
    }

    #[test]
    fn the_own_work_is_due_once_nothing_can_run_without_the_owner() {
        assert_eq!(round_with(Vec::new()).due(), Some(Due::Finish));
        // Parked issues do not hold it up.
        let parked = vec![
            labelled(2, NEEDS_DESIGN),
            labelled(3, IDEA),
            with(4, |issue| issue.assignees = vec![OWNER.to_owned()]),
            with(5, |issue| issue.blocked_by = vec![open(2)]),
            issue(6, "alice"),
        ];
        assert_eq!(round_with(parked).due(), Some(Due::Finish));
        // One that can start does, and so does one that waits for it.
        for issues in [
            vec![issue(2, OWNER)],
            vec![
                issue(2, OWNER),
                with(3, |issue| issue.blocked_by = vec![open(2)]),
            ],
        ] {
            assert_eq!(round_with(issues).due(), None);
        }
    }

    #[test]
    fn an_issue_that_runs_or_still_lands_holds_the_own_work_up() {
        let assigned = |number| {
            let mut issue = with_pr(number);
            issue.assignees = vec![OWNER.to_owned()];
            issue
        };
        let running = round_with(vec![assigned(2)]).busy(on(2, milestone("M1")));
        assert_eq!(running.due(), None);
        let lands = round_with(vec![assigned(2)]).ran(2, Step::Ci, Some(Outcome::Done));
        assert_eq!(lands.due(), None, "its PR lands next");
        let failed = round_with(vec![assigned(2)]).ran(2, Step::Ci, Some(Outcome::Failed));
        assert_eq!(failed.due(), Some(Due::Finish), "the owner's turn");
        let mut refused = round_with(vec![assigned(2)]).ran(2, Step::Ci, Some(Outcome::Done));
        refused.kept.items = vec![Item {
            issue: 2,
            title: String::new(),
            kind: ItemKind::Failed,
            reason: "GitHub refused the merge".to_owned(),
            question: None,
            since: 1,
        }];
        assert_eq!(refused.due(), Some(Due::Finish), "that one is too");
    }

    #[test]
    fn a_round_without_anything_in_it_has_no_own_work() {
        assert_eq!(world(vec![labelled(2, NEEDS_DESIGN)]).due(), None);
        let mut nothing_new = round_with(Vec::new());
        let branch = nothing_new.snapshot.branches.get_mut(ROUND).unwrap();
        branch.ahead = 0;
        assert_eq!(
            nothing_new.due(),
            None,
            "GitHub opens no PR without a commit"
        );
    }

    #[test]
    fn a_round_is_partial_while_planned_issues_of_its_milestone_are_not_in_it() {
        let partial = |issues: Vec<Issue>| {
            let world = round_with(issues);
            let partial = contents(&world.kept.rounds[0], &world.snapshot).partial();
            partial.map(|partial| (partial.to_string(), partial.reason()))
        };
        assert_eq!(partial(Vec::new()), None);
        assert_eq!(partial(vec![labelled(2, IDEA)]), None);
        // Whatever holds them.
        let missing = vec![
            issue(2, OWNER),
            labelled(3, NEEDS_DESIGN),
            with_pr(4),
            issue(5, "alice"),
            labelled(6, IDEA),
        ];
        let says = (
            "1 of 5 issues".to_owned(),
            "1 of 5 issues are in it".to_owned(),
        );
        assert_eq!(partial(missing), Some(says));
        let elsewhere = with(2, |issue| issue.milestone = Some("M2".to_owned()));
        assert_eq!(partial(vec![elsewhere]), None);
    }

    #[test]
    fn what_landed_counts_also_after_it_moved_to_another_milestone() {
        let mut world = round_with(vec![issue(2, OWNER)]);
        let landed = world.snapshot.issues.iter_mut();
        for issue in landed.filter(|issue| issue.landed) {
            issue.milestone = Some("M2".to_owned());
        }
        let contents = contents(&world.kept.rounds[0], &world.snapshot);
        let all = Partial { landed: 1, all: 2 };
        assert_eq!(contents.partial(), Some(all));
    }

    #[test]
    fn a_finished_head_needs_no_own_work_until_something_lands_on_it() {
        let mut world = round_with(Vec::new());
        world.snapshot.prs.push(round_pr(|pr| pr.draft = false));
        world.kept.rounds[0].pr = Some(50);
        world.kept.rounds[0].finished_head = Some("r0".to_owned());
        assert_eq!(world.due(), None);
        world.kept.rounds[0].finished_head = Some("before".to_owned());
        assert_eq!(world.due(), Some(Due::Finish));
    }

    /// The own work is through, and #2 waits for an answer.
    fn partial_round() -> World {
        let mut world = round_with(vec![labelled(2, NEEDS_DESIGN)]);
        world.snapshot.prs.push(round_pr(|_| {}));
        world.kept.rounds[0].pr = Some(50);
        world.kept.rounds[0].finished_head = Some("r0".to_owned());
        world
    }

    #[test]
    fn a_partial_round_that_is_through_waits_for_issues_or_for_the_owner() {
        let mut world = partial_round();
        for ci in [CiStatus::Success, CiStatus::Failure, CiStatus::Pending] {
            world.snapshot.prs.last_mut().unwrap().ci = ci;
            assert_eq!(world.due(), None);
        }
        let mut accepted = partial_round();
        accepted.kept.rounds[0].accepted = true;
        assert_eq!(accepted.due(), Some(Due::Ci));
        accepted.snapshot.prs.last_mut().unwrap().draft = false;
        assert_eq!(accepted.due(), None, "it is ready");
        // As for any other round.
        let mut landed = partial_round();
        landed.kept.rounds[0].finished_head = Some("before".to_owned());
        assert_eq!(landed.due(), Some(Due::Finish));
        let mut conflicts = partial_round();
        conflicts.snapshot.prs.last_mut().unwrap().merge_state = MergeState::Dirty;
        assert_eq!(conflicts.due(), Some(Due::Finish));
        let mut asked = partial_round();
        asked.kept.rounds[0].changes_asked = true;
        assert_eq!(asked.due(), Some(Due::Finish));
    }

    #[test]
    fn a_draft_that_became_complete_only_needs_its_checks() {
        let mut world = partial_round();
        world.snapshot.issues.retain(|issue| issue.number != 2);
        assert_eq!(world.due(), Some(Due::Ci));
        // Where GitHub has no drafts, the owner's turn says that it is not ready yet.
        world.snapshot.prs.last_mut().unwrap().draft = false;
        assert_eq!(world.due(), None);
        world.kept.items = vec![Item {
            issue: 50,
            title: String::new(),
            kind: ItemKind::Look,
            reason: "1 of 2 issues are in it".to_owned(),
            question: None,
            since: 1,
        }];
        assert_eq!(world.due(), Some(Due::Ci));
    }

    #[test]
    fn checks_that_turn_red_at_the_finished_head_are_own_work() {
        let mut world = round_with(Vec::new());
        world.snapshot.prs.push(round_pr(|pr| {
            pr.head_commit = "r0".to_owned();
            pr.ci = CiStatus::Failure;
        }));
        world.kept.rounds[0].finished_head = Some("r0".to_owned());
        assert_eq!(world.due(), Some(Due::Ci));
        // The session found no fix: now it is the owner's turn.
        let failed = world.ran(50, Step::Ci, Some(Outcome::Failed));
        assert_eq!(failed.due(), None);
    }

    #[test]
    fn a_branch_the_driver_only_brought_up_to_date_needs_ci_but_no_session() {
        let mut world = round_with(vec![issue(2, OWNER)]);
        world.kept.rounds[0].updated = true;
        world.kept.rounds[0].finished_head = Some("before".to_owned());
        assert_eq!(world.due(), Some(Due::Ci), "also with issues left");
    }

    #[test]
    fn a_conflict_and_the_owners_wishes_come_before_new_issues() {
        let ready = || vec![issue(2, OWNER)];
        let round = |world: &World| world.kept.rounds[0].clone();
        let world = round_with(ready());
        assert_eq!(
            own_work_due(&round(&world), &world.scene(), true),
            Some(Due::Finish)
        );
        let mut dirty = round_with(ready());
        let pr = round_pr(|pr| pr.merge_state = MergeState::Dirty);
        dirty.snapshot.prs.push(pr);
        assert_eq!(dirty.due(), Some(Due::Finish));
        let mut asked = round_with(ready());
        asked.kept.rounds[0].changes_asked = true;
        assert_eq!(asked.due(), Some(Due::Finish));
    }

    #[test]
    fn own_work_that_asked_or_failed_waits_for_the_owner() {
        let asking = || {
            let mut world = round_with(Vec::new());
            let pr = round_pr(|pr| pr.labels = vec![NEEDS_DESIGN.to_owned()]);
            world.snapshot.prs.push(pr);
            world
        };
        assert_eq!(asking().due(), None);
        for outcome in [Outcome::Failed, Outcome::Killed] {
            let mut world = round_with(Vec::new()).ran(50, Step::Finish, Some(outcome));
            world.snapshot.prs.push(round_pr(|_| {}));
            assert_eq!(world.due(), None, "{outcome:?}");
            world.kept.rounds[0].changes_asked = true;
            assert_eq!(world.due(), Some(Due::Finish), "the owner said so");
        }
    }

    #[test]
    fn a_failed_gate_or_ci_step_runs_again_alone_when_the_owner_wrote_nothing() {
        let world = |step, outcome, change: &dyn Fn(&mut World)| {
            let mut world = round_with(vec![issue(2, OWNER)]).ran(50, step, Some(outcome));
            world.snapshot.prs.push(round_pr(|_| {}));
            world.kept.rounds[0].changes_asked = true;
            world.kept.rounds[0].without_words = true;
            world.log.get_mut(&50).unwrap().gate = (step == Step::Gate).then(|| GateRun {
                command: "ctest".to_owned(),
                head: "r0".to_owned(),
                took: Some(1),
                exit_code: Some(1),
            });
            change(&mut world);
            world.due()
        };
        let failed = |step, change: &dyn Fn(&mut World)| world(step, Outcome::Failed, change);
        for step in [Step::Gate, Step::Ci] {
            assert_eq!(failed(step, &|_| {}), Some(Due::Ci), "{step:?}");
            let stopped = world(step, Outcome::Killed, &|_| {});
            assert_eq!(stopped, Some(Due::Finish), "{step:?}");
        }
        assert_eq!(failed(Step::Finish, &|_| {}), Some(Due::Finish));

        // What a session has to hear or see first.
        let gate = |change: &dyn Fn(&mut World)| failed(Step::Gate, change);
        let words = gate(&|world| world.kept.rounds[0].without_words = false);
        assert_eq!(words, Some(Due::Finish));
        let refused = gate(&|world| {
            let last = world.log.get_mut(&50).unwrap();
            last.gate.as_mut().unwrap().took = None;
        });
        assert_eq!(refused, Some(Due::Finish), "the gate did not run");
        let talked = gate(&|world| {
            let last = world.log.get_mut(&50).unwrap();
            last.talked_to = Some("s-gate".to_owned());
        });
        assert_eq!(talked, Some(Due::Finish));
        let conflict = gate(&|world| {
            let pr = world.snapshot.prs.last_mut().unwrap();
            pr.merge_state = MergeState::Dirty;
        });
        assert_eq!(conflict, Some(Due::Finish));
        // The step began at 20.
        for (at, due) in [(19, Due::Ci), (21, Due::Finish)] {
            let landed = gate(&|world| {
                let mut prs = world.snapshot.prs.iter_mut();
                let pr = prs.find(|pr| pr.base_branch == ROUND).unwrap();
                pr.merged_at = Some(at);
            });
            assert_eq!(landed, Some(due), "landed at {at}");
        }
    }

    #[test]
    fn a_milestone_that_is_off_has_no_own_work() {
        let mut world = round_with(Vec::new());
        world.kept.entries[0].on = false;
        assert_eq!(world.due(), None);
    }

    // The words.

    #[test]
    fn the_rounds_pr_says_why_an_issue_is_not_in_it() {
        let item = |issue, kind, reason: &str| Item {
            issue,
            title: String::new(),
            kind,
            reason: reason.to_owned(),
            question: None,
            since: 1,
        };
        let mut world = world(vec![
            labelled(1, NEEDS_DESIGN),
            issue(2, OWNER),
            labelled(3, IDEA),
            issue(4, OWNER),
            with(5, |issue| issue.blocked_by = vec![open(1), open(3)]),
        ]);
        world.kept.items = vec![
            item(1, ItemKind::Question, "Its session has a question"),
            item(2, ItemKind::Failed, "Its checks are red"),
        ];
        let text = |number| left_out(world.issue(number), &world.scene());
        assert_eq!(text(1), "Waits for your answer");
        assert_eq!(text(2), "Its checks are red");
        assert_eq!(text(3), "Only an idea so far");
        assert_eq!(text(4), "Not started yet");
        assert_eq!(text(5), "Waits for #1, #3");
    }

    #[test]
    fn a_red_pr_does_not_land_by_itself() {
        let mut red = with_pr(2);
        red.assignees = vec![OWNER.to_owned()];
        red.pull_requests[0].ci = CiStatus::Failure;
        let world = round_with(vec![red]).ran(2, Step::Review, Some(Outcome::Failed));
        assert!(can_run(&world.scene(), &milestone("M1")).is_empty());
    }

    // What speaks against starting a milestone.

    const M59: &str = "M59: Shots show in the world";

    fn titled(number: u64, title: &str, open_issues: u32) -> Milestone {
        Milestone {
            number,
            title: title.to_owned(),
            url: String::new(),
            description: String::new(),
            open_issues,
            closed_issues: 0,
            due: None,
        }
    }

    /// These issues, with nothing on, as a read of GitHub has them: with both sides of each
    /// relation.
    fn unstarted(milestones: Vec<Milestone>, mut issues: Vec<Issue>) -> World {
        let blocked: Vec<(u64, Vec<Relation>)> = issues
            .iter()
            .map(|issue| (issue.number, issue.blocked_by.clone()))
            .collect();
        for issue in &mut issues {
            issue.target = "main".to_owned();
            let of = blocked
                .iter()
                .filter(|(_, by)| by.iter().any(|on| on.number == issue.number));
            issue.blocking = of.map(|(number, _)| open(*number)).collect();
        }
        let mut world = world(issues);
        world.kept = Kept::default();
        world.snapshot.milestones = milestones;
        world
    }

    /// `M1` with this description, before its first round.
    fn described(description: &str, issues: Vec<Issue>) -> World {
        let milestone = Milestone {
            description: description.to_owned(),
            ..titled(1, "M1", 1)
        };
        unstarted(vec![milestone], issues)
    }

    fn against(world: &World) -> Vec<String> {
        against_running(&world.snapshot.milestones[0], &world.scene())
    }

    fn blocked_by(number: u64, by: &[u64]) -> Issue {
        with(number, |issue| {
            issue.blocked_by = by.iter().map(|on| open(*on)).collect();
        })
    }

    /// aegis-engine as it was on 2026-12-23, when its milestone M59 ran.
    fn aegis() -> World {
        let m59 = Milestone {
            description: include_str!("../tests/fixtures/github/m59.md").to_owned(),
            ..titled(60, M59, 10)
        };
        let m57 = "M57: A game runs its own flow";
        let m60 = "M60: The renderer draws what the scene says";
        let milestones = vec![
            m59,
            titled(51, "M50: Characters carry props as authored", 0),
            titled(52, "M51: Editor edits stay correct", 0),
            titled(53, "M52: Scenes set their look by area", 0),
            titled(54, "M53: UI for tools", 0),
            titled(55, "M54: Cooking scales with the project", 0),
            titled(56, "M55: Loading spares the frame loop", 0),
            titled(57, "M56: Characters move like a player", 0),
            titled(58, m57, 3),
            titled(59, "M58: A game mixes its sounds", 0),
            titled(61, m60, 9),
            titled(62, "M61: Assets open in editors of their own", 10),
        ];
        let of_m59 = |number: u64, by: &[u64]| Issue {
            milestone: Some(M59.to_owned()),
            ..blocked_by(number, by)
        };
        let issues = vec![
            of_m59(535, &[1095, 1096]),
            of_m59(536, &[764]),
            of(764, m60),
            of(1055, m57),
            of_m59(1092, &[]),
            of_m59(1093, &[1107]),
            of_m59(1094, &[]),
            of_m59(1095, &[]),
            of_m59(1096, &[1095]),
            of_m59(1097, &[535, 1095]),
            of_m59(1098, &[535, 536, 1095]),
            of_m59(1099, &[535, 536, 1092, 1093, 1094, 1095, 1097]),
            of(1107, m60),
        ];
        let mut world = unstarted(milestones, issues);
        let merged = |number| PullRequest {
            state: PrState::Merged,
            ..green_pr(number)
        };
        world.snapshot.prs = [1022, 1023, 1030].map(merged).into();
        world
    }

    #[test]
    fn a_milestone_that_would_run_against_its_description_and_relations_says_so() {
        assert_eq!(
            against(&aegis()),
            [
                "#536 waits for #764, which is not switched on; #1098, #1099 wait for #536",
                "#1093 waits for #1107, which is not switched on; #1099 waits for #1093",
                "Its description waits for M57, which has 3 open issues",
                "Its description waits for M60, which has 9 open issues",
                "Its description waits for #1055, which is open and blocks none of its issues",
                "Order names #1092 before #1095, but nothing makes #1095 wait: \
                 #1095 would start first",
                "Order names #535 before #1096, but nothing makes #1096 wait: \
                 #1096 would start first",
            ]
        );
    }

    #[test]
    fn a_milestone_that_waits_for_nothing_says_nothing() {
        let mut world = aegis();
        world.snapshot.milestones[0].description = "**Target:** M60 and #1055.".to_owned();
        assert_eq!(against(&world).len(), 2, "the relations");
        let world = world.turn_on(milestone("M60: The renderer draws what the scene says"));
        assert_eq!(against(&world), [""; 0]);
    }

    #[test]
    fn a_blocker_counts_as_on_when_the_milestone_or_something_else_takes_it() {
        let issues = || {
            let other = of(7, "M2");
            vec![
                issue(1, OWNER),
                blocked_by(2, &[1]),
                blocked_by(3, &[7]),
                other,
            ]
        };
        let found = ["#3 waits for #7, which is not switched on"];
        assert_eq!(against(&described("", issues())), found);
        for on in [milestone("M2"), Entry::Issue(7)] {
            let world = described("", issues()).turn_on(on);
            assert_eq!(against(&world), [""; 0]);
        }
    }

    #[test]
    fn a_wait_through_others_is_followed_and_an_idea_alone_is_none() {
        let mut idea = blocked_by(3, &[8, 9]);
        idea.labels = vec![IDEA.to_owned()];
        let alone = described("", vec![idea.clone()]);
        assert_eq!(against(&alone), [""; 0]);
        let world = described("", vec![idea, blocked_by(4, &[3]), blocked_by(5, &[4])]);
        assert_eq!(
            against(&world),
            ["#3 waits for #8, #9, which are not switched on; #4, #5 wait for #3"]
        );
    }

    #[test]
    fn outlines_and_decisions_that_others_wait_for_are_named() {
        let outline = |number| with(number, |issue| issue.body = "Outline · later".to_owned());
        let mut idea = outline(2);
        idea.labels = vec![IDEA.to_owned()];
        let world = described(
            "",
            vec![
                outline(1),
                idea,
                labelled(3, NEEDS_DESIGN),
                labelled(4, NEEDS_DESIGN),
                blocked_by(5, &[4]),
            ],
        );
        assert_eq!(
            against(&world),
            [
                "#1 is not written out yet",
                "#4 needs a decision from you, and #5 waits for it",
            ]
        );
    }

    #[test]
    fn a_milestone_is_named_by_its_code_or_its_whole_title() {
        let waits = |text: &str| {
            let mut world = described(&format!("Waits for: {text}"), vec![issue(1, OWNER)]);
            let others = [
                titled(2, "M57: Flow", 1),
                titled(3, "Tidy up", 2),
                titled(4, "M58: Sound", 0),
            ];
            world.snapshot.milestones.extend(others);
            against(&world)
        };
        let flow = ["Its description waits for M57, which has 1 open issue"];
        let tidy = ["Its description waits for Tidy up, which has 2 open issues"];
        assert_eq!(waits("M57's scenes"), flow);
        assert_eq!(waits("M57, M58 and M99"), flow);
        assert_eq!(waits("the milestone Tidy up."), tidy);
        for text in ["M570, AM57, M57_b and M1", "Tidy", "Untidy ups", "nothing"] {
            assert_eq!(waits(text), [""; 0], "{text}");
        }
    }

    #[test]
    fn an_open_pr_and_an_issue_outside_without_a_relation_are_named() {
        let text = "Waits for: #5, #6, #7, #8, #1, #9 and #5 again";
        let issues = vec![blocked_by(1, &[7]), of(6, "M2"), of(7, "M2")];
        let mut world = described(text, issues).turn_on(milestone("M2"));
        let merged = PullRequest {
            state: PrState::Merged,
            ..green_pr(8)
        };
        world.snapshot.prs = vec![green_pr(5), merged];
        assert_eq!(
            against(&world),
            [
                "Its description waits for PR #5, which is still open",
                "Its description waits for #6, which is open and blocks none of its issues",
            ]
        );
    }

    #[test]
    fn an_order_the_relations_keep_is_no_finding() {
        let chain = || vec![issue(1, OWNER), blocked_by(2, &[3]), issue(3, OWNER)];
        // #3 goes first, because #2 waits for it.
        assert_eq!(
            against(&described("Order: #3, #2, #1", chain())),
            ["Order names #2 before #1, but nothing makes #1 wait: #1 would start first"]
        );
        assert_eq!(against(&described("Order: #3, #1, #2", chain())), [""; 0]);
        // One that cannot run has no place in it, and neither has one that goes by itself.
        let held = || vec![issue(1, OWNER), labelled(2, NEEDS_DESIGN), issue(3, OWNER)];
        assert_eq!(against(&described("Order: #2, #1, #3", held())), [""; 0]);
        let world = described("Order: #3, #1", held());
        assert_eq!(against(&world).len(), 1);
        assert_eq!(against(&world.turn_on(Entry::Issue(3))), [""; 0]);
    }

    #[test]
    fn a_paragraph_goes_from_its_name_to_the_next_empty_line() {
        let text =
            "Target: x\r\n\r\n## __waits FOR:__ #1\r\nand #2\r\n \r\n#3\r\n\r\n**Order:** #4";
        assert_eq!(numbers(&paragraph(text, WAITS_FOR).unwrap()), [1, 2]);
        assert_eq!(numbers(&paragraph(text, ORDER).unwrap()), [4]);
        assert_eq!(paragraph("In Order: #1\n\nÖrder: #2", ORDER), None);
    }

    #[test]
    fn numbers_come_once_and_in_the_order_of_the_text() {
        let text = "(#1043–#1047), o/r#7, #12ab, # 5, #9's, PR #3 and #9; #99999999999999999999";
        assert_eq!(numbers(text), [1043, 1047, 9, 3]);
    }

    #[test]
    fn the_question_shows_eight_sentences_at_most() {
        let sentences = |count: usize| -> Vec<String> {
            let numbers = 1..=count;
            numbers.map(|number| format!("Sentence {number}")).collect()
        };
        let few = before_running("M59: Shots", &sentences(2));
        assert_eq!(few, "Before M59 runs:\nSentence 1.\nSentence 2.");
        let all = before_running("Tidy up", &sentences(8));
        assert!(all.ends_with("\nSentence 8."), "{all}");
        let many = before_running("Tidy up", &sentences(11));
        assert!(many.starts_with("Before Tidy up runs:\n"), "{many}");
        assert!(many.ends_with("\nSentence 8.\nAnd 3 more."), "{many}");
    }
}
