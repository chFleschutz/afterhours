//! Picks the next issue, stacking on a PR that waits for the owner when nothing else is
//! ready, and sorts the milestone into the dashboard groups that GitHub alone decides. Pure
//! functions with no I/O, so every rule is a unit test.
//!
//! Design doc: "Picking issues", "Merging", "Dashboard", "Safety and failures" (prompt
//! injection).

use std::cmp::Reverse;

use crate::github::{CiStatus, Issue, PrState, PullRequest};
use crate::model::{IssueRef, NeedsYouItem, PrLink};
use crate::pipeline::{MergeDecision, merge_gate};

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

/// The issue to take next: the first ready issue without an open PR, from `origin/main`.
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
    issue
        .pull_requests
        .iter()
        .any(|pr| pr.state == PrState::Open)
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

/// The dashboard groups that GitHub alone decides. "Running now" and the rest of "Needs you"
/// are the driver's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Groups {
    /// Open issues with a comment from anyone but the owner.
    pub needs_you: Vec<NeedsYouItem>,
    /// Ready issues in pick order.
    pub ready_next: Vec<IssueRef>,
    /// Open issues whose PR is open, green (or without checks) and not a draft, and which
    /// the merge gate does not let the driver merge; the note says why when the issue has `auto-merge`.
    pub waiting_for_merge: Vec<IssueRef>,
    /// Open issues blocked by an open issue, or labelled `needs-design`.
    pub blocked: Vec<IssueRef>,
    /// Closed issues.
    pub done: Vec<IssueRef>,
}

/// Sorts the milestone's issues into [`Groups`].
///
/// Each issue lands in at most one of Done, Blocked, Waiting for your merge and Ready next,
/// checked in that order; an open issue that fits none (assigned without a waiting PR,
/// labelled `idea`, or written by someone else) is the driver's to show. The comment flag in
/// Needs you comes on top of the issue's group. `never` lists the labels that never
/// auto-merge.
pub fn groups(issues: &[Issue], milestone: &str, owner: &str, never: &[String]) -> Groups {
    let mut sorted: Vec<&Issue> = issues
        .iter()
        .filter(|issue| in_milestone(issue, milestone))
        .collect();
    sorted.sort_by_key(|issue| issue.number);

    let mut groups = Groups::default();
    for issue in sorted {
        if issue.open {
            let others = outside_commenters(issue, owner);
            if !others.is_empty() {
                groups.needs_you.push(NeedsYouItem {
                    issue: issue_ref(issue),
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
        } else if let Some(note) = blocked_note(issue) {
            groups.blocked.push(IssueRef {
                note: Some(note),
                ..issue_ref(issue)
            });
        } else if let Some((pr, note)) = waiting_pr(issue, owner, never) {
            groups.waiting_for_merge.push(IssueRef {
                pr: Some(pr_link(pr)),
                note,
                ..issue_ref(issue)
            });
        }
    }
    groups.ready_next = ready(issues, milestone, owner)
        .into_iter()
        .filter(|issue| waiting_pr(issue, owner, never).is_none())
        .map(issue_ref)
        .collect();
    groups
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
fn waiting_pr<'a>(
    issue: &'a Issue,
    owner: &str,
    never: &[String],
) -> Option<(&'a PullRequest, Option<String>)> {
    let pr = issue.pull_requests.iter().find(|pr| {
        pr.state == PrState::Open
            && !pr.draft
            && matches!(pr.ci, CiStatus::Success | CiStatus::None)
    })?;
    let reason = match merge_gate(issue, pr, owner, never) {
        MergeDecision::Merge => return None,
        MergeDecision::UpdateBranch => "behind main".to_owned(),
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

fn issue_ref(issue: &Issue) -> IssueRef {
    IssueRef::new(issue.number, issue.title.clone(), issue.url.clone())
}

fn pr_link(pr: &PullRequest) -> PrLink {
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
                approved(|i| i.pull_requests[0].merge_state = MergeState::Behind),
                "behind main",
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
    fn issues_the_driver_shows_are_in_no_github_group() {
        let mut assigned = issue(1, OWNER);
        assigned.assignees = vec![OWNER.to_owned()];
        let mut idea = issue(2, OWNER);
        idea.labels = vec!["idea".to_owned()];
        let groups = groups(&[assigned, idea, issue(3, "alice")], "M1", OWNER, &[]);
        assert_eq!(groups, Groups::default());
    }

    #[test]
    fn issues_of_another_milestone_are_left_out() {
        let mut elsewhere = issue(1, OWNER);
        elsewhere.milestone = Some("M2".to_owned());
        elsewhere.open = false;
        assert_eq!(groups(&[elsewhere], "M1", OWNER, &[]), Groups::default());
    }
}
