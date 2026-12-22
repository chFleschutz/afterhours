//! Picks the next issue: one the owner handed back first, then a ready one, then one stacked
//! on a PR that waits for the owner; nothing new while too many PRs wait. Also sorts the
//! milestone into the dashboard groups. Pure functions of what GitHub and the run log say,
//! with no I/O, so every rule is a unit test.
//!
//! Design doc: "Picking issues", "Merging", "Dashboard", "Safety and failures" (prompt
//! injection).

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

use crate::github::{CiStatus, Issue, PrState, PullRequest};
use crate::model::{IssueRef, NeedsYouItem, NeedsYouKind, PrLink, ReviewHold, Step};
use crate::pipeline::{MergeDecision, merge_gate};
use crate::store::{Outcome, StepRecord};

/// Label of an issue that waits for the owner's answer; it is never picked.
pub const NEEDS_DESIGN: &str = "needs-design";
/// Label of an issue that is not planned work yet; it is never picked.
pub const IDEA: &str = "idea";
/// Label with which the owner approves merging without them.
pub const AUTO_MERGE: &str = "auto-merge";
/// The branch PRs merge into when they are not stacked.
pub const MAIN: &str = "main";
/// The most PRs a stack holds: the waiting PR at its bottom and the one stacked on it.
pub const MAX_STACK: usize = 2;

/// Where an issue's branch starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Base {
    /// `origin/main`.
    Main,
    /// The branch of the PR that waits for the owner on the issue's only open blocker.
    Stacked { branch: String },
}

impl Base {
    /// The branch the issue's PR merges into.
    pub fn branch(&self) -> &str {
        match self {
            Self::Main => MAIN,
            Self::Stacked { branch } => branch,
        }
    }
}

/// The issue to take next and where its branch starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick<'a> {
    pub issue: &'a Issue,
    pub base: Base,
}

/// The newest step of each issue in the run log, by issue number.
pub type LastSteps = HashMap<u64, StepRecord>;

/// What the driver does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice<'a> {
    /// Start this issue.
    Start(Pick<'a>),
    /// Carry on with an issue the owner handed back, at this step of its open PR.
    Continue { issue: &'a Issue, step: Step },
    /// An issue could start, but too many PRs wait for the owner.
    Hold(ReviewHold),
    /// Nothing is ready.
    Idle,
}

/// What to do next. An issue the owner handed back comes first: it finishes work that is
/// already there. A new issue starts only while fewer than `max_waiting` PRs (0: no limit)
/// wait for the owner.
pub fn choose<'a>(
    issues: &'a [Issue],
    milestone: &str,
    owner: &str,
    max_waiting: u32,
    log: &LastSteps,
) -> Choice<'a> {
    if let Some(&(issue, step)) = handed_back(issues, milestone, owner, log).first() {
        return Choice::Continue { issue, step };
    }
    let Some(pick) = next(issues, milestone, owner) else {
        return Choice::Idle;
    };
    let waiting = waiting_prs(issues, milestone, owner, log);
    if max_waiting > 0 && waiting >= max_waiting {
        return Choice::Hold(ReviewHold {
            waiting,
            limit: max_waiting,
        });
    }
    Choice::Start(pick)
}

/// How many PRs wait for the owner before a pick, when no issue runs: open, not a draft and
/// closing an issue of the milestone. The PR of an issue the owner handed back waits for the
/// driver instead.
fn waiting_prs(issues: &[Issue], milestone: &str, owner: &str, log: &LastSteps) -> u32 {
    let waiting: BTreeSet<u64> = issues
        .iter()
        .filter(|issue| in_milestone(issue, milestone))
        .filter(|issue| back_at(issue, owner, log).is_none())
        .flat_map(|issue| &issue.pull_requests)
        .filter(|pr| pr.state == PrState::Open && !pr.draft)
        .map(|pr| pr.number)
        .collect();
    u32::try_from(waiting.len()).unwrap_or(u32::MAX)
}

/// The issues with an open PR that the owner handed back, in pick order, each with the step
/// it carries on at.
fn handed_back<'a>(
    issues: &'a [Issue],
    milestone: &str,
    owner: &str,
    log: &LastSteps,
) -> Vec<(&'a Issue, Step)> {
    let mut back: Vec<(&Issue, Step)> = issues
        .iter()
        .filter(|issue| in_milestone(issue, milestone))
        .filter_map(|issue| Some((issue, back_at(issue, owner, log)?)))
        .collect();
    back.sort_by_key(|(issue, _)| (Reverse(open_blocked_count(issue)), issue.number));
    back
}

/// Where an issue with an open PR carries on once the owner handed it back by unassigning it
/// (and removing `needs-design`), or `None` when they have not. The driver keeps every issue
/// it works on assigned, so an unassigned one with a PR from an earlier run is the owner's
/// doing. Its blockers do not matter: the PR is there already.
///
/// See [`step_back`] for the step.
pub fn back_at(issue: &Issue, owner: &str, log: &LastSteps) -> Option<Step> {
    let last = log.get(&issue.number)?;
    if !issue.open || !pickable(issue, owner) || !has_open_pr(issue) {
        return None;
    }
    Some(step_back(last))
}

/// The step an issue with an open PR carries on at when the owner hands it back after `last`.
/// It always begins with a session, because the owner may have commented on the PR and
/// green CI alone must not merge over that: a stopped fix-ci session goes on, everything
/// else begins with the review, which takes up the owner's comments first.
pub fn step_back(last: &StepRecord) -> Step {
    match (last.step, last.outcome) {
        (Step::Ci, Some(Outcome::Killed) | None) if last.session_id.is_some() => Step::Ci,
        _ => Step::Review,
    }
}

/// Where the branch of an issue the driver already took starts: from the open PR of its only
/// open blocker, else from `origin/main`.
pub fn base_of(issues: &[Issue], issue: &Issue) -> Base {
    let stacked = match open_blockers(issue)[..] {
        [blocker] => issues
            .iter()
            .find(|other| other.number == blocker)
            .and_then(open_pr),
        _ => None,
    };
    stacked.map_or(Base::Main, |pr| Base::Stacked {
        branch: pr.head_branch.clone(),
    })
}

/// Whether handing the issue back (removing the owner's assignment and `needs-design`) gives
/// the driver something to do that it would not do now.
fn waits_for_hand_back(issue: &Issue, owner: &str, log: &LastSteps) -> bool {
    let mut back = issue.clone();
    back.assignees.retain(|login| !same_login(login, owner));
    back.labels
        .retain(|label| !label.eq_ignore_ascii_case(NEEDS_DESIGN));
    let changes = !pickable(issue, owner) && pickable(&back, owner);
    issue.open && changes && (!has_open_pr(issue) || back_at(&back, owner, log).is_some())
}

/// Why the driver must not merge the issue's PR on its own although the merge gate would let
/// it through: the run log says the owner stopped it, or its review never finished.
pub fn unfinished(last: Option<&StepRecord>) -> Option<&'static str> {
    let last = last?;
    match (last.step, last.outcome) {
        (_, Some(Outcome::Killed)) => Some("stopped by you before it was finished"),
        (Step::Review, Some(Outcome::Done)) | (Step::Ci, _) => None,
        (Step::Implement | Step::Review, _) => Some("its review did not finish"),
    }
}

/// [`merge_gate`] for a PR outside its issue's own run, which also holds back an unfinished
/// one.
pub fn merge_decision(
    issue: &Issue,
    pr: &PullRequest,
    owner: &str,
    never: &[String],
    log: &LastSteps,
) -> MergeDecision {
    let decision = merge_gate(issue, pr, owner, never);
    match unfinished(log.get(&issue.number)) {
        Some(reason) if !matches!(decision, MergeDecision::Wait(_)) => {
            MergeDecision::Wait(reason.to_owned())
        }
        _ => decision,
    }
}

/// The new issue to take next: the first ready issue without an open PR, from `origin/main`.
/// With none, the first issue in pick order that would be ready but for one open blocker
/// whose PR waits for the owner, stacked on that PR's branch while the stack stays within
/// [`MAX_STACK`] PRs. `None` means idle.
pub fn next<'a>(issues: &'a [Issue], milestone: &str, owner: &str) -> Option<Pick<'a>> {
    if let Some(issue) = ready(issues, milestone, owner)
        .into_iter()
        .find(|issue| !has_open_pr(issue))
    {
        return Some(Pick {
            issue,
            base: Base::Main,
        });
    }
    let mut stackable: Vec<(&Issue, &PullRequest)> = issues
        .iter()
        .filter(|issue| {
            issue.open
                && in_milestone(issue, milestone)
                && pickable(issue, owner)
                && !has_open_pr(issue)
        })
        .filter_map(|issue| {
            let [blocker] = open_blockers(issue)[..] else {
                return None;
            };
            let blocker = issues.iter().find(|other| other.number == blocker)?;
            let pr = blocker
                .pull_requests
                .iter()
                .find(|pr| waits_for_owner(pr))?;
            (prs_in_stack(issues, pr) < MAX_STACK).then_some((issue, pr))
        })
        .collect();
    stackable.sort_by_key(|(issue, _)| (Reverse(open_blocked_count(issue)), issue.number));
    stackable.into_iter().next().map(|(issue, pr)| Pick {
        issue,
        base: Base::Stacked {
            branch: pr.head_branch.clone(),
        },
    })
}

/// A PR that waits for the owner: open, not a draft, green and with every review thread
/// resolved. The `auto-merge` label does not matter here: until the driver merges, such a
/// PR waits too.
fn waits_for_owner(pr: &PullRequest) -> bool {
    pr.state == PrState::Open
        && !pr.draft
        && pr.ci == CiStatus::Success
        && pr.unresolved_threads == 0
}

fn has_open_pr(issue: &Issue) -> bool {
    open_pr(issue).is_some()
}

/// The issue's open PR.
pub fn open_pr(issue: &Issue) -> Option<&PullRequest> {
    issue
        .pull_requests
        .iter()
        .find(|pr| pr.state == PrState::Open)
}

/// How many open PRs a stack holds from `pr` down to `main`, following each PR's base
/// branch to the open PR whose head it is. Stops at [`MAX_STACK`] + 1, so a cycle ends.
fn prs_in_stack(issues: &[Issue], pr: &PullRequest) -> usize {
    let mut count = 1;
    let mut base = pr.base_branch.as_str();
    while base != MAIN && count <= MAX_STACK {
        let below = issues
            .iter()
            .flat_map(|issue| &issue.pull_requests)
            .find(|other| other.state == PrState::Open && other.head_branch == base);
        let Some(below) = below else { break };
        count += 1;
        base = &below.base_branch;
    }
    count
}

/// The ready issues of `milestone` in pick order: the one that blocks the most open issues
/// first, then the lowest number.
///
/// An issue is ready when it is open and in the milestone, no open issue blocks it, nobody
/// is assigned, it has neither `needs-design` nor `idea`, and `owner` wrote it.
pub fn ready<'a>(issues: &'a [Issue], milestone: &str, owner: &str) -> Vec<&'a Issue> {
    let mut ready: Vec<&Issue> = issues
        .iter()
        .filter(|issue| is_ready(issue, milestone, owner))
        .collect();
    ready.sort_by_key(|issue| (Reverse(open_blocked_count(issue)), issue.number));
    ready
}

fn is_ready(issue: &Issue, milestone: &str, owner: &str) -> bool {
    issue.open
        && in_milestone(issue, milestone)
        && !has_open_blocker(issue)
        && pickable(issue, owner)
}

/// The ready rule's conditions that do not look at blockers.
fn pickable(issue: &Issue, owner: &str) -> bool {
    issue.assignees.is_empty()
        && !issue.has_label(NEEDS_DESIGN)
        && !issue.has_label(IDEA)
        && issue
            .author
            .as_deref()
            .is_some_and(|author| same_login(author, owner))
}

/// The numbers of the issue's open blockers.
fn open_blockers(issue: &Issue) -> Vec<u64> {
    issue
        .blocked_by
        .iter()
        .filter(|blocker| blocker.open)
        .map(|blocker| blocker.number)
        .collect()
}

fn in_milestone(issue: &Issue, milestone: &str) -> bool {
    issue.milestone.as_deref() == Some(milestone)
}

fn has_open_blocker(issue: &Issue) -> bool {
    issue.blocked_by.iter().any(|blocker| blocker.open)
}

fn open_blocked_count(issue: &Issue) -> usize {
    issue.blocking.iter().filter(|other| other.open).count()
}

/// GitHub logins are case-insensitive.
fn same_login(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The dashboard groups one read of the milestone gives. "Running now" and the rest of "Needs
/// you" are the driver's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Groups {
    /// Open issues with a comment from anyone but the owner.
    pub needs_you: Vec<NeedsYouItem>,
    /// Issues in the order the driver takes them: handed back, then ready. When nothing is
    /// ready, the one it would stack on a waiting PR.
    pub ready_next: Vec<IssueRef>,
    /// Open issues whose PR is open, green (or without checks) and not a draft, and which
    /// the merge gate does not let the driver merge; the note says why when the issue has `auto-merge`.
    pub waiting_for_merge: Vec<IssueRef>,
    /// Open issues blocked by an open issue, or labelled `needs-design`.
    pub blocked: Vec<IssueRef>,
    /// Closed issues.
    pub done: Vec<IssueRef>,
    /// Open issues in no other group; the note says why the driver does not take them.
    pub not_queued: Vec<IssueRef>,
    /// The open issues labelled `needs-design`: their question is not answered yet.
    pub asking: Vec<u64>,
    /// Every open issue of the milestone.
    pub open: Vec<u64>,
    /// The open issues the driver takes again only when the owner hands them back.
    pub hand_back: Vec<u64>,
}

/// Sorts the milestone's issues into [`Groups`].
///
/// Each issue lands in one of Done, Ready next, Blocked, Waiting for your merge and Not
/// queued, so none gets lost. The comment flag in Needs you comes on top of the issue's
/// group. `never` lists the labels that never auto-merge.
pub fn groups(
    issues: &[Issue],
    milestone: &str,
    owner: &str,
    never: &[String],
    log: &LastSteps,
) -> Groups {
    let mut sorted: Vec<&Issue> = issues
        .iter()
        .filter(|issue| in_milestone(issue, milestone))
        .collect();
    sorted.sort_by_key(|issue| issue.number);

    let mut ready_next: Vec<IssueRef> = handed_back(issues, milestone, owner, log)
        .into_iter()
        .map(|(issue, step)| IssueRef {
            pr: open_pr(issue).map(pr_link),
            note: Some(format!("handed back: goes on with {}", step_words(step))),
            ..issue_ref(issue)
        })
        .collect();
    ready_next.extend(
        ready(issues, milestone, owner)
            .into_iter()
            .filter(|issue| !has_open_pr(issue))
            .map(issue_ref),
    );
    if ready_next.is_empty()
        && let Some(Pick { issue, base }) = next(issues, milestone, owner)
    {
        ready_next.push(IssueRef {
            note: Some(format!("builds on the open PR from {}", base.branch())),
            ..issue_ref(issue)
        });
    }
    let queued: Vec<u64> = ready_next.iter().map(|i| i.number).collect();
    let mut groups = Groups {
        ready_next,
        ..Groups::default()
    };
    for issue in sorted {
        if issue.open {
            groups.open.push(issue.number);
            if waits_for_hand_back(issue, owner, log) {
                groups.hand_back.push(issue.number);
            }
            if issue.has_label(NEEDS_DESIGN) {
                groups.asking.push(issue.number);
            }
            let others = outside_commenters(issue, owner);
            if !others.is_empty() {
                groups.needs_you.push(NeedsYouItem {
                    issue: issue_ref(issue),
                    kind: NeedsYouKind::Comment,
                    reason: format!("comment from {}", others.join(", ")),
                });
            }
        }

        if !issue.open {
            let merged = issue
                .pull_requests
                .iter()
                .find(|pr| pr.state == PrState::Merged);
            groups.done.push(IssueRef {
                pr: merged.map(pr_link),
                ..issue_ref(issue)
            });
        } else if queued.contains(&issue.number) {
            // Listed in Ready next already.
        } else if let Some(note) = blocked_note(issue) {
            groups.blocked.push(IssueRef {
                note: Some(note),
                ..issue_ref(issue)
            });
        } else if let Some((pr, note)) = waiting_pr(issue, owner, never, log) {
            groups.waiting_for_merge.push(IssueRef {
                pr: Some(pr_link(pr)),
                note,
                ..issue_ref(issue)
            });
        } else {
            groups.not_queued.push(IssueRef {
                pr: open_pr(issue).map(pr_link),
                note: Some(not_queued_note(issue, owner, never, log)),
                ..issue_ref(issue)
            });
        }
    }
    groups
}

/// The step an issue carries on at, in words.
fn step_words(step: Step) -> &'static str {
    match step {
        Step::Implement => "the implementation",
        Step::Review => "the review",
        Step::Ci => "CI",
    }
}

/// Why the driver does not take an open issue that is neither blocked nor waiting for a
/// merge: the state of its open PR, else the ready rule's condition it misses.
fn not_queued_note(issue: &Issue, owner: &str, never: &[String], log: &LastSteps) -> String {
    if let Some(pr) = open_pr(issue) {
        return match pr.ci {
            _ if pr.draft => "its PR is a draft".to_owned(),
            CiStatus::Failure => "CI failed on its PR".to_owned(),
            CiStatus::Pending => "CI runs on its PR".to_owned(),
            CiStatus::Success | CiStatus::None => {
                match merge_decision(issue, pr, owner, never, log) {
                    MergeDecision::Merge => "merges on its own next".to_owned(),
                    MergeDecision::UpdateBranch => {
                        "behind its base branch: updated and merged next".to_owned()
                    }
                    MergeDecision::Undecided => {
                        "GitHub has not decided whether its PR can merge".to_owned()
                    }
                    MergeDecision::Wait(reason) => {
                        unfinished(log.get(&issue.number)).map_or(reason, str::to_owned)
                    }
                }
            }
        };
    }
    if issue.has_label(IDEA) {
        return format!("labelled {IDEA}");
    }
    // GitHub closes the issue some seconds after the merge.
    let mut merged = issue.pull_requests.iter();
    if let Some(pr) = merged.find(|pr| pr.state == PrState::Merged) {
        return format!("PR #{} merged, but the issue is still open", pr.number);
    }
    if let Some(pr) = issue.pull_requests.last() {
        return format!("PR #{} was closed without a merge", pr.number);
    }
    match issue.author.as_deref() {
        Some(author) if same_login(author, owner) => {
            format!("assigned to {}", issue.assignees.join(", "))
        }
        Some(author) => format!("written by {author}, not by you"),
        None => "written by a deleted account".to_owned(),
    }
}

/// Why an open issue is blocked, or `None` when it is not.
fn blocked_note(issue: &Issue) -> Option<String> {
    let mut open_blockers: Vec<u64> = issue
        .blocked_by
        .iter()
        .filter(|blocker| blocker.open)
        .map(|blocker| blocker.number)
        .collect();
    open_blockers.sort_unstable();
    let blockers: Vec<String> = open_blockers
        .iter()
        .map(|number| format!("#{number}"))
        .collect();
    let mut reasons = Vec::new();
    if !blockers.is_empty() {
        reasons.push(format!("blocked by {}", blockers.join(", ")));
    }
    if issue.has_label(NEEDS_DESIGN) {
        reasons.push(NEEDS_DESIGN.to_owned());
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// The issue's PR that waits for the owner's merge, with a note: open, not a draft and green
/// on its head commit (or without checks, for a project without CI on PRs), but the merge
/// gate does not let the driver merge it. The note says
/// why when the issue has `auto-merge`, since then the owner expects the driver to merge,
/// and else names unresolved review threads.
/// `None` for a PR the driver merges, updates or asks GitHub about again on its own, and for
/// one whose review did not finish.
fn waiting_pr<'a>(
    issue: &'a Issue,
    owner: &str,
    never: &[String],
    log: &LastSteps,
) -> Option<(&'a PullRequest, Option<String>)> {
    if unfinished(log.get(&issue.number)).is_some() {
        return None;
    }
    let pr = issue.pull_requests.iter().find(|pr| {
        pr.state == PrState::Open
            && !pr.draft
            && matches!(pr.ci, CiStatus::Success | CiStatus::None)
    })?;
    let reason = match merge_gate(issue, pr, owner, never) {
        MergeDecision::Merge | MergeDecision::UpdateBranch | MergeDecision::Undecided => {
            return None;
        }
        MergeDecision::Wait(reason) => reason,
    };
    let note = match pr.unresolved_threads {
        _ if issue.has_label(AUTO_MERGE) => Some(reason),
        0 => None,
        1 => Some("1 unresolved review thread".to_owned()),
        n => Some(format!("{n} unresolved review threads")),
    };
    Some((pr, note))
}

/// Distinct logins other than the owner's among the issue's commenters, in order.
pub(crate) fn outside_commenters<'a>(issue: &'a Issue, owner: &str) -> Vec<&'a str> {
    let mut others: Vec<&str> = Vec::new();
    for login in &issue.comment_authors {
        if !same_login(login, owner) && !others.iter().any(|seen| same_login(seen, login)) {
            others.push(login);
        }
    }
    others
}

pub(crate) fn issue_ref(issue: &Issue) -> IssueRef {
    IssueRef {
        auto_merge: issue.has_label(AUTO_MERGE),
        ..IssueRef::new(issue.number, issue.title.clone(), issue.url.clone())
    }
}

pub(crate) fn pr_link(pr: &PullRequest) -> PrLink {
    PrLink {
        number: pr.number,
        url: pr.url.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::fake::{green_pr, issue};
    use crate::github::{MergeState, Relation};

    const OWNER: &str = "owner";

    fn open(number: u64) -> Relation {
        Relation { number, open: true }
    }

    fn closed(number: u64) -> Relation {
        Relation {
            number,
            open: false,
        }
    }

    /// The groups when the run log is empty.
    fn groups(issues: &[Issue], milestone: &str, owner: &str, never: &[String]) -> Groups {
        super::groups(issues, milestone, owner, never, &LastSteps::new())
    }

    /// A run log with the newest step of each issue.
    fn log(steps: &[(u64, Step, Option<Outcome>)]) -> LastSteps {
        steps
            .iter()
            .map(|&(issue, step, outcome)| {
                let record = StepRecord {
                    id: 1,
                    issue,
                    step,
                    attempt: 1,
                    session_id: None,
                    worktree: None,
                    branch: None,
                    started_at: 0,
                    ended_at: None,
                    outcome,
                };
                (issue, record)
            })
            .collect()
    }

    fn ready_numbers(issues: &[Issue]) -> Vec<u64> {
        ready(issues, "M1", OWNER)
            .iter()
            .map(|issue| issue.number)
            .collect()
    }

    fn numbers(refs: &[IssueRef]) -> Vec<u64> {
        refs.iter().map(|issue| issue.number).collect()
    }

    // Ready rule: each condition alone.

    #[test]
    fn a_plain_open_issue_by_the_owner_is_ready() {
        assert_eq!(ready_numbers(&[issue(1, OWNER)]), [1]);
    }

    #[test]
    fn a_closed_issue_is_not_ready() {
        let mut closed_issue = issue(1, OWNER);
        closed_issue.open = false;
        assert!(ready_numbers(&[closed_issue]).is_empty());
    }

    #[test]
    fn an_issue_in_another_milestone_is_not_ready() {
        let mut elsewhere = issue(1, OWNER);
        elsewhere.milestone = Some("M2".to_owned());
        let mut no_milestone = issue(2, OWNER);
        no_milestone.milestone = None;
        assert!(ready_numbers(&[elsewhere, no_milestone]).is_empty());
    }

    #[test]
    fn an_issue_with_an_open_blocker_is_not_ready() {
        let mut blocked = issue(2, OWNER);
        blocked.blocked_by = vec![open(1)];
        assert!(ready_numbers(&[blocked]).is_empty());
    }

    #[test]
    fn an_issue_whose_blockers_are_all_closed_is_ready() {
        let mut unblocked = issue(2, OWNER);
        unblocked.blocked_by = vec![closed(1)];
        assert_eq!(ready_numbers(&[unblocked]), [2]);
    }

    #[test]
    fn an_assigned_issue_is_not_ready() {
        let mut assigned = issue(1, OWNER);
        assigned.assignees = vec![OWNER.to_owned()];
        assert!(ready_numbers(&[assigned]).is_empty());
    }

    #[test]
    fn an_issue_labelled_needs_design_is_not_ready() {
        let mut labelled = issue(1, OWNER);
        labelled.labels = vec!["needs-design".to_owned()];
        assert!(ready_numbers(&[labelled]).is_empty());
    }

    #[test]
    fn an_issue_labelled_idea_is_not_ready() {
        let mut labelled = issue(1, OWNER);
        labelled.labels = vec!["idea".to_owned()];
        assert!(ready_numbers(&[labelled]).is_empty());
    }

    #[test]
    fn an_issue_written_by_someone_else_is_not_ready() {
        let by_someone = issue(1, "alice");
        let mut by_a_deleted_account = issue(2, OWNER);
        by_a_deleted_account.author = None;
        assert!(ready_numbers(&[by_someone, by_a_deleted_account]).is_empty());
    }

    #[test]
    fn the_owner_login_matches_case_insensitively() {
        assert_eq!(ready_numbers(&[issue(1, "Owner")]), [1]);
    }

    // Pick order: both tie-breaks.

    #[test]
    fn the_issue_blocking_the_most_open_issues_comes_first() {
        let mut blocks_one = issue(1, OWNER);
        blocks_one.blocking = vec![open(10)];
        let mut blocks_two = issue(2, OWNER);
        blocks_two.blocking = vec![open(10), open(11)];
        // Closed issues it blocks do not count.
        let mut blocks_closed = issue(3, OWNER);
        blocks_closed.blocking = vec![closed(10), closed(11), closed(12)];
        assert_eq!(
            ready_numbers(&[blocks_one, blocks_two, blocks_closed]),
            [2, 1, 3]
        );
    }

    #[test]
    fn equal_blockers_go_by_the_lowest_number() {
        let mut high = issue(7, OWNER);
        high.blocking = vec![open(10)];
        let mut low = issue(4, OWNER);
        low.blocking = vec![open(11)];
        assert_eq!(ready_numbers(&[high, low, issue(9, OWNER)]), [4, 7, 9]);
    }

    // Next pick and stacking.

    fn waiting_pr_on(number: u64, head: &str, base: &str) -> Issue {
        let mut blocker = issue(number, OWNER);
        blocker.assignees = vec![OWNER.to_owned()];
        let mut pr = green_pr(number + 100);
        pr.head_branch = head.to_owned();
        pr.base_branch = base.to_owned();
        blocker.pull_requests = vec![pr];
        blocker
    }

    fn blocked_by(number: u64, blockers: &[u64]) -> Issue {
        let mut blocked = issue(number, OWNER);
        blocked.blocked_by = blockers.iter().map(|&n| open(n)).collect();
        blocked
    }

    fn pick(issues: &[Issue]) -> Option<(u64, Base)> {
        next(issues, "M1", OWNER).map(|pick| (pick.issue.number, pick.base))
    }

    fn stacked(branch: &str) -> Base {
        Base::Stacked {
            branch: branch.to_owned(),
        }
    }

    #[test]
    fn the_next_pick_is_the_first_ready_issue_from_main() {
        let mut key = issue(3, OWNER);
        key.blocking = vec![open(9)];
        assert_eq!(pick(&[issue(1, OWNER), key]), Some((3, Base::Main)));
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn a_ready_issue_with_an_open_pr_is_not_picked() {
        let mut red = green_pr(9);
        red.ci = CiStatus::Failure;
        let mut with_pr = issue(1, OWNER);
        with_pr.pull_requests = vec![red];
        assert_eq!(pick(&[with_pr, issue(2, OWNER)]), Some((2, Base::Main)));
    }

    #[test]
    fn another_ready_issue_comes_before_stacking() {
        let issues = [
            waiting_pr_on(1, "feat/one", MAIN),
            blocked_by(2, &[1]),
            issue(3, OWNER),
        ];
        assert_eq!(pick(&issues), Some((3, Base::Main)));
    }

    #[test]
    fn with_nothing_else_ready_the_issue_stacks_on_the_waiting_branch() {
        let issues = [waiting_pr_on(1, "feat/one", MAIN), blocked_by(2, &[1])];
        assert_eq!(pick(&issues), Some((2, stacked("feat/one"))));
    }

    #[test]
    fn no_stack_on_a_pr_that_does_not_wait_for_the_owner() {
        for change in [
            (|pr: &mut PullRequest| pr.ci = CiStatus::Pending) as fn(&mut PullRequest),
            |pr| pr.ci = CiStatus::Failure,
            |pr| pr.unresolved_threads = 1,
            |pr| pr.draft = true,
        ] {
            let mut blocker = waiting_pr_on(1, "feat/one", MAIN);
            change(&mut blocker.pull_requests[0]);
            assert_eq!(pick(&[blocker, blocked_by(2, &[1])]), None);
        }
    }

    #[test]
    fn no_stack_when_more_than_one_blocker_is_open() {
        let issues = [
            waiting_pr_on(1, "feat/one", MAIN),
            waiting_pr_on(3, "feat/three", MAIN),
            blocked_by(2, &[1, 3]),
        ];
        assert_eq!(pick(&issues), None);
    }

    #[test]
    fn a_stacked_issue_still_follows_the_ready_rule() {
        let mut assigned = blocked_by(2, &[1]);
        assigned.assignees = vec![OWNER.to_owned()];
        let mut labelled = blocked_by(3, &[1]);
        labelled.labels = vec![NEEDS_DESIGN.to_owned()];
        let by_someone = {
            let mut issue = blocked_by(4, &[1]);
            issue.author = Some("alice".to_owned());
            issue
        };
        let issues = [
            waiting_pr_on(1, "feat/one", MAIN),
            assigned,
            labelled,
            by_someone,
        ];
        assert_eq!(pick(&issues), None);
    }

    #[test]
    fn a_stack_holds_at_most_two_prs() {
        // #1's PR is on main, #2's PR is stacked on it: #3 would make three.
        let issues = [
            waiting_pr_on(1, "feat/one", MAIN),
            {
                let mut second = waiting_pr_on(2, "feat/two", "feat/one");
                second.blocked_by = vec![open(1)];
                second
            },
            blocked_by(3, &[2]),
        ];
        assert_eq!(pick(&issues), None);
        // On the bottom PR there is room.
        let issues = [issues[0].clone(), issues[1].clone(), blocked_by(4, &[1])];
        assert_eq!(pick(&issues), Some((4, stacked("feat/one"))));
    }

    #[test]
    fn a_cycle_of_base_branches_ends() {
        let issues = [
            waiting_pr_on(1, "feat/one", "feat/two"),
            waiting_pr_on(2, "feat/two", "feat/one"),
            blocked_by(3, &[1]),
        ];
        assert_eq!(pick(&issues), None);
    }

    #[test]
    fn stack_candidates_go_in_pick_order() {
        let mut key = blocked_by(5, &[1]);
        key.blocking = vec![open(9)];
        let issues = [waiting_pr_on(1, "feat/one", MAIN), blocked_by(2, &[1]), key];
        assert_eq!(pick(&issues), Some((5, stacked("feat/one"))));
    }

    // What to do next: handed back issues, the review limit.

    fn choice(issues: &[Issue], max_waiting: u32, log: &LastSteps) -> Choice<'static> {
        // The choice borrows from the issues; leaking them keeps the tests short.
        let issues: &'static [Issue] = Vec::leak(issues.to_vec());
        choose(issues, "M1", OWNER, max_waiting, log)
    }

    fn started(choice: &Choice) -> Option<u64> {
        match choice {
            Choice::Start(pick) => Some(pick.issue.number),
            _ => None,
        }
    }

    #[test]
    fn at_the_review_limit_nothing_new_is_picked() {
        let issues = [
            waiting_pr_on(1, "feat/one", MAIN),
            waiting_pr_on(2, "feat/two", MAIN),
            waiting_pr_on(3, "feat/three", MAIN),
            issue(4, OWNER),
        ];
        let none = LastSteps::new();
        let hold = choice(&issues, 3, &none);
        let Choice::Hold(hold) = hold else {
            panic!("expected a hold, got {hold:?}");
        };
        assert_eq!((hold.waiting, hold.limit), (3, 3));
        assert_eq!(hold.reason(), "3 PRs wait for your review");
        assert!(matches!(choice(&issues, 1, &none), Choice::Hold(_)));

        // One below the limit, and with the limit off, the pick goes on.
        assert_eq!(started(&choice(&issues[1..], 3, &none)), Some(4));
        assert_eq!(started(&choice(&issues, 0, &none)), Some(4));
    }

    #[test]
    fn the_review_limit_holds_stacking_too() {
        let issues = [waiting_pr_on(1, "feat/one", MAIN), blocked_by(2, &[1])];
        let none = LastSteps::new();
        assert!(matches!(choice(&issues, 1, &none), Choice::Hold(_)));
        assert_eq!(started(&choice(&issues, 2, &none)), Some(2));
    }

    #[test]
    fn only_open_ready_prs_of_the_milestone_count_for_the_limit() {
        let mut draft = waiting_pr_on(1, "feat/one", MAIN);
        draft.pull_requests[0].draft = true;
        let mut merged = waiting_pr_on(2, "feat/two", MAIN);
        merged.pull_requests[0].state = PrState::Merged;
        let mut elsewhere = waiting_pr_on(3, "feat/three", MAIN);
        elsewhere.milestone = Some("M2".to_owned());
        let none = LastSteps::new();
        let mut issues = vec![draft, merged, elsewhere, issue(9, OWNER)];
        assert_eq!(started(&choice(&issues, 1, &none)), Some(9));
        // A red PR waits for the owner as well: nobody else takes it on.
        let mut red = waiting_pr_on(4, "feat/four", MAIN);
        red.pull_requests[0].ci = CiStatus::Failure;
        issues.push(red);
        assert!(matches!(choice(&issues, 1, &none), Choice::Hold(_)));
        // One PR that closes two issues is one PR.
        let mut twin = waiting_pr_on(5, "feat/four", MAIN);
        twin.pull_requests = issues[4].pull_requests.clone();
        issues.push(twin);
        assert_eq!(started(&choice(&issues, 2, &none)), Some(9));
    }

    #[test]
    fn without_anything_to_start_there_is_no_hold() {
        let issues = [waiting_pr_on(1, "feat/one", MAIN)];
        assert_eq!(choice(&issues, 1, &LastSteps::new()), Choice::Idle);
    }

    fn unassigned_pr(number: u64) -> Issue {
        let mut issue = waiting_pr_on(number, "feat/x", MAIN);
        issue.assignees.clear();
        issue
    }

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
            // It waited for the owner: the review takes up their comments.
            (Step::Ci, Some(Outcome::Done), Step::Review),
            (Step::Implement, Some(Outcome::Done), Step::Review),
            (Step::Implement, Some(Outcome::Killed), Step::Review),
        ] {
            let issue = unassigned_pr(1);
            let log = log(&[(1, step, outcome)]);
            assert_eq!(
                back_at(&issue, OWNER, &log),
                Some(back),
                "{step:?} {outcome:?}"
            );
            // Ahead of a new issue, and whatever the review limit says.
            match choice(&[self::issue(9, OWNER), issue], 1, &log) {
                Choice::Continue { issue, step } => {
                    assert_eq!((issue.number, step), (1, back));
                }
                other => panic!("expected #1 to go on, got {other:?}"),
            }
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
            let mut last = log(&[(1, Step::Ci, outcome)]).remove(&1).unwrap();
            last.session_id = Some("s-fix".to_owned());
            assert_eq!(step_back(&last), back, "{outcome:?}");
        }
    }

    #[test]
    fn an_issue_taken_before_keeps_the_base_of_its_blockers_pr() {
        let blocker = waiting_pr_on(1, "feat/one", MAIN);
        let mut blocked = issue(2, OWNER);
        blocked.blocked_by = vec![open(1)];
        // Claimed already, unlike what the picker takes.
        blocked.assignees = vec![OWNER.to_owned()];
        let issues = [blocker, blocked];
        assert_eq!(
            base_of(&issues, &issues[1]),
            Base::Stacked {
                branch: "feat/one".to_owned()
            }
        );
        assert_eq!(base_of(&issues, &issues[0]), Base::Main);
    }

    #[test]
    fn an_issue_is_not_handed_back_while_it_is_the_owners() {
        let steps = log(&[(1, Step::Review, Some(Outcome::Killed))]);
        assert_eq!(
            back_at(&waiting_pr_on(1, "feat/x", MAIN), OWNER, &steps),
            None,
            "still assigned"
        );
        let mut asking = unassigned_pr(1);
        asking.labels = vec![NEEDS_DESIGN.to_owned()];
        assert_eq!(back_at(&asking, OWNER, &steps), None);
        assert_eq!(
            back_at(&unassigned_pr(1), OWNER, &LastSteps::new()),
            None,
            "a PR the driver knows nothing about"
        );
        assert_eq!(
            back_at(&issue(1, OWNER), OWNER, &steps),
            None,
            "without a PR it is an ordinary pick"
        );
    }

    #[test]
    fn a_stopped_pr_is_not_merged_behind_the_owners_back() {
        let mut approved = waiting_pr_on(1, "feat/x", MAIN);
        approved.labels = vec![AUTO_MERGE.to_owned()];
        let pr = &approved.pull_requests[0];
        let decide =
            |step, outcome| merge_decision(&approved, pr, OWNER, &[], &log(&[(1, step, outcome)]));
        for (step, outcome) in [
            (Step::Implement, Some(Outcome::Done)),
            (Step::Review, Some(Outcome::Killed)),
            (Step::Review, Some(Outcome::Failed)),
            (Step::Ci, Some(Outcome::Killed)),
        ] {
            assert!(
                matches!(decide(step, outcome), MergeDecision::Wait(_)),
                "{step:?} {outcome:?}"
            );
        }
        for (step, outcome) in [
            (Step::Review, Some(Outcome::Done)),
            (Step::Ci, Some(Outcome::Done)),
        ] {
            assert_eq!(decide(step, outcome), MergeDecision::Merge);
        }
        let none = LastSteps::new();
        assert_eq!(
            merge_decision(&approved, pr, OWNER, &[], &none),
            MergeDecision::Merge
        );
    }

    // Groups.

    #[test]
    fn ready_issues_are_in_ready_next_in_pick_order() {
        let mut key = issue(3, OWNER);
        key.blocking = vec![open(5)];
        let groups = groups(&[issue(1, OWNER), key], "M1", OWNER, &[]);
        assert_eq!(numbers(&groups.ready_next), [3, 1]);
        assert!(groups.blocked.is_empty() && groups.done.is_empty());
    }

    #[test]
    fn a_green_reviewed_pr_without_auto_merge_waits_for_the_owner() {
        let mut waiting = issue(1, OWNER);
        waiting.assignees = vec![OWNER.to_owned()];
        waiting.pull_requests = vec![green_pr(9)];
        let groups = groups(&[waiting], "M1", OWNER, &[]);
        assert_eq!(numbers(&groups.waiting_for_merge), [1]);
        assert_eq!(groups.waiting_for_merge[0].pr.as_ref().unwrap().number, 9);
    }

    #[test]
    fn a_pr_without_checks_waits_for_the_owner_and_never_auto_merges() {
        let mut no_ci = issue(1, OWNER);
        no_ci.labels = vec!["auto-merge".to_owned()];
        no_ci.assignees = vec![OWNER.to_owned()];
        let mut pr = green_pr(9);
        pr.ci = CiStatus::None;
        no_ci.pull_requests = vec![pr];
        let groups = groups(&[no_ci], "M1", OWNER, &[]);
        assert_eq!(numbers(&groups.waiting_for_merge), [1]);
        assert_eq!(
            groups.waiting_for_merge[0].note.as_deref(),
            Some("CI is not green on the head commit")
        );
    }

    #[test]
    fn a_pr_that_is_not_green_reviewed_and_ready_does_not_wait_for_the_owner() {
        let mut red = green_pr(9);
        red.ci = CiStatus::Failure;
        let mut pending = green_pr(9);
        pending.ci = CiStatus::Pending;
        let mut draft = green_pr(9);
        draft.draft = true;
        let mut merged = green_pr(9);
        merged.state = PrState::Merged;
        for pr in [red, pending, draft, merged] {
            let mut with_pr = issue(1, OWNER);
            with_pr.assignees = vec![OWNER.to_owned()];
            with_pr.pull_requests = vec![pr.clone()];
            let groups = groups(&[with_pr], "M1", OWNER, &[]);
            assert!(groups.waiting_for_merge.is_empty(), "{pr:?}");
        }
    }

    #[test]
    fn an_auto_merge_issue_the_gate_lets_through_does_not_wait_for_the_owner() {
        let mut approved = issue(1, OWNER);
        approved.labels = vec!["auto-merge".to_owned()];
        approved.assignees = vec![OWNER.to_owned()];
        approved.pull_requests = vec![green_pr(9)];
        assert!(
            groups(&[approved], "M1", OWNER, &[])
                .waiting_for_merge
                .is_empty()
        );
    }

    #[test]
    fn every_other_green_pr_waits_for_the_owner_with_the_gates_reason() {
        let approved = |change: fn(&mut Issue)| {
            let mut issue = issue(1, OWNER);
            issue.labels = vec!["auto-merge".to_owned()];
            issue.assignees = vec![OWNER.to_owned()];
            issue.pull_requests = vec![green_pr(9)];
            change(&mut issue);
            issue
        };
        let never = ["needs-gpu".to_owned()];
        for (issue, note) in [
            (
                approved(|i| i.labels.push("needs-gpu".to_owned())),
                "labelled needs-gpu, which never auto-merges",
            ),
            (
                approved(|i| i.comment_authors = vec!["alice".to_owned()]),
                "comment from alice",
            ),
            (
                approved(|i| i.pull_requests[0].unresolved_threads = 2),
                "2 unresolved review threads",
            ),
            (
                approved(|i| i.pull_requests[0].merge_state = MergeState::Dirty),
                "conflicts with its base branch",
            ),
            (
                approved(|i| {
                    i.labels.clear();
                    i.pull_requests[0].unresolved_threads = 1;
                }),
                "1 unresolved review thread",
            ),
        ] {
            let groups = groups(&[issue], "M1", OWNER, &never);
            assert_eq!(numbers(&groups.waiting_for_merge), [1], "{note}");
            assert_eq!(groups.waiting_for_merge[0].note.as_deref(), Some(note));
        }
    }

    #[test]
    fn a_pr_the_driver_still_works_on_says_so_and_does_not_wait_for_the_owner() {
        let approved = |change: fn(&mut PullRequest)| {
            let mut issue = waiting_pr_on(1, "feat/x", MAIN);
            issue.labels = vec![AUTO_MERGE.to_owned()];
            change(&mut issue.pull_requests[0]);
            issue
        };
        for (issue, note) in [
            (approved(|_| {}), "merges on its own next"),
            (approved(|pr| pr.behind = Some(2)), "behind its base branch"),
            (approved(|pr| pr.behind = None), "has not decided"),
            (approved(|pr| pr.ci = CiStatus::Pending), "CI runs"),
            (approved(|pr| pr.ci = CiStatus::Failure), "CI failed"),
            (approved(|pr| pr.draft = true), "draft"),
        ] {
            let groups = groups(&[issue], "M1", OWNER, &[]);
            assert!(groups.waiting_for_merge.is_empty(), "{note}");
            let listed = &groups.not_queued[0];
            assert!(listed.note.as_ref().unwrap().contains(note), "{listed:?}");
            assert_eq!(listed.pr.as_ref().unwrap().number, 101);
        }
    }

    #[test]
    fn a_stopped_pr_is_listed_with_why_it_goes_no_further() {
        let log = log(&[(1, Step::Review, Some(Outcome::Killed))]);
        let issues = [waiting_pr_on(1, "feat/x", MAIN)];
        let groups = super::groups(&issues, "M1", OWNER, &[], &log);
        assert!(groups.waiting_for_merge.is_empty());
        assert_eq!(
            groups.not_queued[0].note.as_deref(),
            Some("stopped by you before it was finished")
        );
    }

    #[test]
    fn a_handed_back_pr_is_first_in_ready_next() {
        let log = log(&[(5, Step::Ci, Some(Outcome::Failed))]);
        let issues = [issue(1, OWNER), unassigned_pr(5)];
        let groups = super::groups(&issues, "M1", OWNER, &[], &log);
        assert_eq!(numbers(&groups.ready_next), [5, 1]);
        assert_eq!(
            groups.ready_next[0].note.as_deref(),
            Some("handed back: goes on with the review")
        );
        assert!(groups.waiting_for_merge.is_empty() && groups.not_queued.is_empty());
    }

    #[test]
    fn with_nothing_ready_the_stacked_pick_is_ready_next() {
        let issues = [
            waiting_pr_on(1, "feat/one", MAIN),
            blocked_by(2, &[1]),
            blocked_by(3, &[1]),
        ];
        let groups = groups(&issues, "M1", OWNER, &[]);
        assert_eq!(numbers(&groups.ready_next), [2]);
        assert_eq!(
            groups.ready_next[0].note.as_deref(),
            Some("builds on the open PR from feat/one")
        );
        assert_eq!(numbers(&groups.blocked), [3]);
    }

    #[test]
    fn an_issue_blocked_by_an_open_issue_is_blocked_with_its_blockers() {
        let mut blocked = issue(5, OWNER);
        blocked.blocked_by = vec![open(4), closed(2), open(1)];
        let groups = groups(&[blocked], "M1", OWNER, &[]);
        assert_eq!(numbers(&groups.blocked), [5]);
        assert_eq!(groups.blocked[0].note.as_deref(), Some("blocked by #1, #4"));
        assert!(groups.ready_next.is_empty());
    }

    #[test]
    fn an_issue_labelled_needs_design_is_blocked() {
        let mut stopped = issue(5, OWNER);
        stopped.labels = vec!["needs-design".to_owned()];
        stopped.pull_requests = vec![green_pr(9)];
        let groups = groups(&[stopped], "M1", OWNER, &[]);
        assert_eq!(numbers(&groups.blocked), [5]);
        assert_eq!(groups.blocked[0].note.as_deref(), Some("needs-design"));
        assert_eq!(groups.asking, [5]);
        assert!(groups.waiting_for_merge.is_empty());
    }

    #[test]
    fn closed_issues_are_done_with_their_merged_pr() {
        let mut merged = issue(1, OWNER);
        merged.open = false;
        let mut pr = green_pr(9);
        pr.state = PrState::Merged;
        merged.pull_requests = vec![pr];
        let mut closed_plain = issue(2, "alice");
        closed_plain.open = false;
        closed_plain.comment_authors = vec!["alice".to_owned()];
        let groups = groups(&[closed_plain, merged], "M1", OWNER, &[]);
        assert_eq!(numbers(&groups.done), [1, 2]);
        assert_eq!(groups.done[0].pr.as_ref().unwrap().number, 9);
        assert_eq!(groups.done[1].pr, None);
        assert!(groups.needs_you.is_empty(), "closed issues are not flagged");
    }

    #[test]
    fn a_comment_from_anyone_but_the_owner_needs_you() {
        let mut commented = issue(1, OWNER);
        commented.comment_authors = vec![
            OWNER.to_owned(),
            "alice".to_owned(),
            "bob".to_owned(),
            "Alice".to_owned(),
        ];
        let mut owner_only = issue(2, OWNER);
        owner_only.comment_authors = vec!["OWNER".to_owned()];
        let groups = groups(&[commented, owner_only], "M1", OWNER, &[]);
        assert_eq!(groups.needs_you.len(), 1);
        assert_eq!(groups.needs_you[0].issue.number, 1);
        assert_eq!(groups.needs_you[0].reason, "comment from alice, bob");
        // The flag comes on top: the issue is still ready.
        assert_eq!(numbers(&groups.ready_next), [1, 2]);
    }

    #[test]
    fn an_open_issue_whose_pr_is_over_says_so() {
        let mut merged = waiting_pr_on(1, "feat/x", MAIN);
        merged.assignees = vec![OWNER.to_owned()];
        merged.pull_requests[0].state = PrState::Merged;
        let pr = merged.pull_requests[0].number;
        let groups = groups(&[merged], "M1", OWNER, &[]);
        assert_eq!(
            groups.not_queued[0].note,
            Some(format!("PR #{pr} merged, but the issue is still open"))
        );

        let mut closed = waiting_pr_on(2, "feat/y", MAIN);
        closed.assignees = vec![OWNER.to_owned()];
        closed.pull_requests[0].state = PrState::Closed;
        let pr = closed.pull_requests[0].number;
        let groups = super::groups(&[closed], "M1", OWNER, &[], &LastSteps::new());
        assert_eq!(
            groups.not_queued[0].note,
            Some(format!("PR #{pr} was closed without a merge"))
        );
        assert_eq!(groups.hand_back, [2]);
    }

    #[test]
    fn only_an_issue_the_driver_would_take_again_can_be_handed_back() {
        let assigned = |number: u64| {
            let mut issue = waiting_pr_on(number, "feat/x", MAIN);
            issue.assignees = vec![OWNER.to_owned()];
            issue
        };
        let mut asking = issue(3, OWNER);
        asking.labels = vec![NEEDS_DESIGN.to_owned()];
        let mut theirs = issue(4, OWNER);
        theirs.assignees = vec!["alice".to_owned()];
        // #1 has a PR from an earlier run, #2 one the driver never worked on; #5 is ready.
        let issues = [assigned(1), assigned(2), asking, theirs, issue(5, OWNER)];
        let log = log(&[(1, Step::Ci, Some(Outcome::Done))]);
        let groups = super::groups(&issues, "M1", OWNER, &[], &log);
        assert_eq!(groups.open, [1, 2, 3, 4, 5]);
        assert_eq!(groups.hand_back, [1, 3]);
    }

    #[test]
    fn every_other_open_issue_is_not_queued_with_the_reason() {
        let mut assigned = issue(1, OWNER);
        assigned.assignees = vec![OWNER.to_owned()];
        let mut idea = issue(2, OWNER);
        idea.labels = vec!["idea".to_owned()];
        let groups = groups(&[assigned, idea, issue(3, "alice")], "M1", OWNER, &[]);
        let notes: Vec<&str> = groups
            .not_queued
            .iter()
            .filter_map(|issue| issue.note.as_deref())
            .collect();
        assert_eq!(
            notes,
            [
                "assigned to owner",
                "labelled idea",
                "written by alice, not by you"
            ]
        );
        assert_eq!(
            Groups {
                not_queued: Vec::new(),
                ..groups
            },
            Groups {
                open: vec![1, 2, 3],
                hand_back: vec![1],
                ..Groups::default()
            }
        );
    }

    #[test]
    fn issues_of_another_milestone_are_left_out() {
        let mut elsewhere = issue(1, OWNER);
        elsewhere.milestone = Some("M2".to_owned());
        elsewhere.open = false;
        assert_eq!(groups(&[elsewhere], "M1", OWNER, &[]), Groups::default());
    }
}
