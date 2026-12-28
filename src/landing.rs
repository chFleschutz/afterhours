//! When a PR may merge, and what the PR of a round says. Pure functions of what GitHub and the
//! run log say.
//!
//! Two gates: [`land_gate`] is for an issue's PR into its round's branch, which the driver
//! merges by itself. [`owner_gate`] is for a PR into the default branch, which only the owner's
//! Merge does.

use std::fmt::Write as _;
use std::mem;

use crate::changes::Changed;
use crate::github::{
    CiStatus, Issue, MergeState, PrNow, PrState, PullRequest, Snapshot, is_closing_word,
};
use crate::model::{Before, Decision, Step};
use crate::picker::{self, NEEDS_DESIGN, Partial, Scene};
use crate::state::Said;
use crate::store::{GateRun, Outcome, StepRecord};

/// The block of a round's PR that afterhours writes. Everything around it is the finish
/// session's or the owner's.
const BLOCK_BEGIN: &str = "<!-- afterhours:issues -->";
const BLOCK_END: &str = "<!-- /afterhours:issues -->";
/// From this length on the block names no more decisions: GitHub takes 65536 characters.
const LONG_BLOCK: usize = 40_000;
/// The longest text of one decision in the block, in characters.
const LONG_DECISION: usize = 500;
/// The same for something the owner has to do before the merge. It often ends with a command.
const LONG_BEFORE: usize = 2_000;
/// The longest gate command in the block. It names what ran, and need not run from there.
const LONG_COMMAND: usize = 200;
/// The longest milestone's title in front of the counts: GitHub takes 256 characters for both.
const LONG_TITLE: usize = 200;
/// How much of such a text the question before a merge has. The page shows it whole.
const SHORT_BEFORE: usize = 200;
/// How many of them that question names.
const MOST_BEFORE: usize = 3;
/// How wide the block shows a picture that changed, in pixels.
const PICTURE: u32 = 400;
/// The most comment authors a read of a PR has.
const MOST_COMMENTS: usize = 100;

/// What [`land_gate`] decides about an issue's PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Landing {
    /// Every condition holds: the driver merges it.
    Land,
    /// It lacks commits of its base: the driver updates it, and CI has to pass again.
    UpdateBranch,
    /// It conflicts with its base: a session resolves that, and CI has to pass again.
    Conflict,
    /// CI has not passed on the head commit yet: wait for it, and fix what is red.
    Checks,
    /// GitHub has not said yet whether it can merge: ask again.
    Undecided,
    /// Only the owner can let it land, for this reason.
    Look(String),
    /// It does not land now, and nothing about it is the owner's turn because of that.
    Wait(&'static str),
}

/// What the driver knows about an issue's PR and GitHub does not.
#[derive(Debug, Clone, Copy)]
pub struct Grounds<'a> {
    /// The owner's login.
    pub owner: &'a str,
    /// The issue's target is the branch of an open round.
    pub round: bool,
    /// The newest step of the issue that still counts.
    pub last: Option<&'a StepRecord>,
    /// The owner lets this head land as it is, and nobody said anything since.
    pub approved: bool,
    /// The driver waited for checks on a PR like this one, and there were none.
    pub no_checks: bool,
}

/// Whether the driver merges `pr` of `issue` into its round's branch.
///
/// Only one that afterhours reviewed and finished lands: a step that failed, or that the owner
/// stopped, is never landed over. No one but the owner may have commented, and every finding of
/// the review has to be resolved, unless the owner saw that and lets this very head land.
///
/// One into the default branch waits for the owner's Merge, which takes no draft: so that one is
/// their turn, too.
pub fn land_gate(issue: &Issue, pr: &PullRequest, grounds: &Grounds) -> Landing {
    if pr.state != PrState::Open {
        return Landing::Wait("the PR is not open");
    }
    if issue.has_label(NEEDS_DESIGN) {
        return Landing::Wait("it waits for the owner's answer");
    }
    if let Some(reason) = not_through(grounds.last, pr) {
        return Landing::Wait(reason);
    }
    if pr.base_branch != issue.target {
        return Landing::Wait("it merges into another branch than its round's");
    }
    if pr.draft || pr.merge_state == MergeState::Draft {
        return Landing::Look("Its PR is a draft".to_owned());
    }
    if !grounds.round {
        return Landing::Wait("it merges into the default branch, which only the owner does");
    }
    if !grounds.approved
        && let Some(reason) = unseen(issue, pr, grounds)
    {
        return Landing::Look(reason);
    }
    // GitHub starts no checks on a PR that conflicts, so waiting for them would never end.
    if pr.merge_state == MergeState::Dirty {
        return Landing::Conflict;
    }
    match pr.ci {
        CiStatus::Success => {}
        CiStatus::None if grounds.no_checks => {}
        CiStatus::None | CiStatus::Pending | CiStatus::Failure => return Landing::Checks,
    }
    match (pr.merge_state, pr.behind) {
        (MergeState::Behind, _) | (_, Some(1..)) => Landing::UpdateBranch,
        (MergeState::Blocked, _) => {
            Landing::Look("A rule for the milestone's branch on GitHub blocks the merge".to_owned())
        }
        (MergeState::Unknown, _) | (_, None) => Landing::Undecided,
        // Unstable: a check that GitHub does not ask for failed or runs, but those above say
        // that all is well.
        _ => Landing::Land,
    }
}

/// Why the run log does not let the PR land: afterhours has not brought it to its end.
fn not_through(last: Option<&StepRecord>, pr: &PullRequest) -> Option<&'static str> {
    let Some(last) = last else {
        return Some("afterhours did not make it");
    };
    if last.branch.as_ref() != Some(&pr.head_branch) {
        return Some("afterhours works on another branch for the issue");
    }
    match (last.step, last.outcome) {
        (Step::Implement, Some(Outcome::Done)) => Some("it is not reviewed yet"),
        (_, Some(Outcome::Done)) => None,
        (_, Some(Outcome::Failed)) => Some("its last step failed"),
        (_, Some(Outcome::Killed)) => Some("the owner stopped its last step"),
        (_, Some(Outcome::Stopped)) => Some("its session has a question"),
        (_, None) => Some("its last step is not finished"),
    }
}

/// What the owner has to look at before the PR lands.
fn unseen(issue: &Issue, pr: &PullRequest, grounds: &Grounds) -> Option<String> {
    if let Some(said) = said_by_others(&[issue], pr, grounds.owner) {
        return Some(said);
    }
    let author = pr.author.as_deref();
    if !author.is_some_and(|author| author.eq_ignore_ascii_case(grounds.owner)) {
        return Some(match author {
            Some(author) => format!("Its PR is by {author}"),
            None => "Its PR is by a deleted account".to_owned(),
        });
    }
    match pr.unresolved_threads {
        0 => {}
        1 => return Some("The review left one finding open".to_owned()),
        n => return Some(format!("The review left {n} findings open")),
    }
    let talked = grounds.last.is_some_and(|last| last.talked_to.is_some());
    talked.then(|| "You talked to its session after the review".to_owned())
}

/// How much others said about an issue and its PR, and how much of the review is open.
pub fn said(issue: &Issue, pr: &PullRequest, owner: &str) -> Said {
    let comments = issue.comment_authors.iter().chain(&pr.comment_authors);
    let others = comments.chain(&pr.reviewers);
    let others = others.filter(|login| !login.eq_ignore_ascii_case(owner));
    Said {
        others: u32::try_from(others.count()).unwrap_or(u32::MAX),
        threads: pr.unresolved_threads,
    }
}

/// Who but the owner said something on `pr` or on one of its `issues`, or may have. It says when
/// that is on the issue: the way from there leads to the PR.
pub fn said_by_others(issues: &[&Issue], pr: &PullRequest, owner: &str) -> Option<String> {
    let on_issues = || issues.iter().flat_map(|issue| &issue.comment_authors);
    let on_pr = || pr.comment_authors.iter().chain(&pr.reviewers);
    let others = picker::others(on_issues().chain(on_pr()), owner);
    if !others.is_empty() {
        let place = match (
            picker::others(on_issues(), owner).is_empty(),
            picker::others(on_pr(), owner).is_empty(),
        ) {
            (true, _) => "",
            (_, true) => " on the issue",
            _ => ", also on the issue",
        };
        return Some(format!("{} commented{place}", others.join(", ")));
    }
    let unread = |issue: &&Issue| {
        let count = usize::try_from(issue.comment_count).unwrap_or(usize::MAX);
        count > issue.comment_authors.len()
    };
    (issues.iter().any(unread) || pr.comment_authors.len() >= MOST_COMMENTS)
        .then(|| "It has more comments than afterhours reads".to_owned())
}

/// [`land_gate`] with what `scene` says about the issue. One the owner handed back goes on with
/// a review first.
pub fn gate_for(issue: &Issue, pr: &PullRequest, scene: &Scene) -> Landing {
    let kept = scene.kept;
    // The checks may take a while after the owner's word: what is new since then they never saw.
    let now = said(issue, pr, scene.owner);
    let approved = kept
        .word_for(pr)
        .is_some_and(|word| now.others <= word.said.others && now.threads <= word.said.threads);
    if !approved && picker::back_at(issue, scene).is_some() {
        return Landing::Wait("the owner handed it back");
    }
    if unfinished_twin(issue, pr, scene).is_some() {
        return Landing::Wait("another issue of the PR is not finished");
    }
    if let Some(reason) = strayed(issue, pr, scene) {
        return Landing::Look(reason);
    }
    let mut rounds = kept.rounds.iter();
    land_gate(
        issue,
        pr,
        &Grounds {
            owner: scene.owner,
            round: rounds.any(|round| round.is_open() && round.branch == issue.target),
            last: scene.log.get(&issue.number),
            approved,
            no_checks: kept.no_checks.round,
        },
    )
}

/// Why the PR of an issue that afterhours is through with is not the one it worked on: it comes
/// from another branch. Without the owner it would wait for ever.
fn strayed(issue: &Issue, pr: &PullRequest, scene: &Scene) -> Option<String> {
    let last = scene.log.get(&issue.number)?;
    let through = last.step != Step::Implement && last.outcome == Some(Outcome::Done);
    let branch = last.branch.as_ref()?;
    // One that another issue's session made, or that goes elsewhere, is none of this one's.
    let others =
        |on: &StepRecord| on.issue != issue.number && on.branch == Some(pr.head_branch.clone());
    let own = pr.base_branch == issue.target && !scene.log.values().any(others);
    (through && own && *branch != pr.head_branch).then(|| from_elsewhere(pr, branch))
}

/// The sentence for a PR that does not come from `branch`, where its issue's sessions worked.
pub fn from_elsewhere(pr: &PullRequest, branch: &str) -> String {
    let (number, head) = (pr.number, &pr.head_branch);
    format!("Its PR #{number} comes from the branch `{head}`, not from its worktree's `{branch}`")
}

/// Whether `pr`, which the gate let through, may still merge as it is `now`. Only the owner's
/// click brings something into the `default` branch, so where it goes counts once more. And once
/// the `round`'s own PR has merged, nobody takes along what goes into its branch.
pub fn still_lands(pr: &PullRequest, now: &PrNow, round: Option<&PrNow>, default: &str) -> bool {
    now.state == PrState::Open
        && now.head_commit == pr.head_commit
        && now.base_branch == pr.base_branch
        && now.base_branch != default
        && round.is_none_or(|round| round.state != PrState::Merged)
}

/// Whether the new head of a PR only brings `base_head` into `old_head`, as GitHub's update of a
/// branch does. A commit on top of the old head has that one as its first parent too.
pub fn is_update(now: &PrNow, old_head: &str, base_head: &str) -> bool {
    now.head_parents == [old_head, base_head]
}

/// Another issue that `pr` closes too and that afterhours works on in the same branch, but is not
/// through with.
pub fn unfinished_twin(issue: &Issue, pr: &PullRequest, scene: &Scene) -> Option<u64> {
    let mut others = scene.snapshot.issues.iter().filter(|other| {
        let mut prs = other.pull_requests.iter();
        other.number != issue.number && prs.any(|own| own.number == pr.number)
    });
    let twin = others.find(|other| {
        let last = scene.log.get(&other.number);
        let here = last.filter(|last| last.branch.as_ref() == Some(&pr.head_branch));
        here.is_some_and(|last| !is_through(Some(last), pr))
    });
    twin.map(|twin| twin.number)
}

/// Whether afterhours brought the PR to its end: nothing failed, was stopped or is left to do.
pub fn is_through(last: Option<&StepRecord>, pr: &PullRequest) -> bool {
    not_through(last, pr).is_none()
}

/// Whether the PR of an issue that goes by itself waits for the owner's Merge: it is through, and
/// it merges into the default branch, where nothing goes without them.
pub fn waits_for_merge(issue: &Issue, pr: &PullRequest, scene: &Scene) -> bool {
    let default = &scene.snapshot.repo.default_branch;
    issue.target == *default
        && pr.base_branch == *default
        && !pr.draft
        && !issue.has_label(NEEDS_DESIGN)
        && is_through(scene.log.get(&issue.number), pr)
        && picker::back_at(issue, scene).is_none()
        && unfinished_twin(issue, pr, scene).is_none()
}

/// What [`owner_gate`] decides about the owner's Merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerMerge {
    Merge,
    /// It works, but this is worth knowing first.
    Confirm(String),
    /// GitHub would not take it, or it is not what the owner saw.
    Refuse(String),
}

/// Whether the owner's Merge of `pr`, which they saw at `seen_head`, goes ahead. `before` is what
/// [`before_merging`] says about it, and `said` what [`said_by_others`] does. With `anyway` they
/// have read what is worth knowing.
pub fn owner_gate(
    pr: &PullRequest,
    seen_head: &str,
    before: &[Before],
    said: Option<String>,
    anyway: bool,
) -> OwnerMerge {
    let refuse = |text: &str| OwnerMerge::Refuse(text.to_owned());
    match pr.state {
        PrState::Open => {}
        PrState::Merged => return refuse("It is merged already."),
        PrState::Closed => return refuse("Its PR is closed."),
    }
    if pr.head_commit != seen_head {
        return refuse("It changed since you looked: look again, then merge.");
    }
    if pr.draft || pr.merge_state == MergeState::Draft {
        return refuse("Its PR is still a draft.");
    }
    if pr.merge_state == MergeState::Dirty {
        return refuse(&format!("It conflicts with {}.", pr.base_branch));
    }
    if anyway {
        return OwnerMerge::Merge;
    }
    let checks = match pr.ci {
        CiStatus::Success => None,
        CiStatus::Failure => Some("Its checks failed."),
        CiStatus::Pending => Some("Its checks still run."),
        CiStatus::None => Some("No checks ran on it."),
    };
    let threads = match pr.unresolved_threads {
        0 => None,
        1 => Some("One review thread is open.".to_owned()),
        n => Some(format!("{n} review threads are open.")),
    };
    let known: Vec<String> = to_do_first(before)
        .into_iter()
        .chain(checks.map(str::to_owned))
        .chain(threads)
        .chain(said.map(|said| format!("{said}.")))
        .collect();
    if known.is_empty() {
        return OwnerMerge::Merge;
    }
    OwnerMerge::Confirm(known.join(" "))
}

/// What the owner has to do before a merge, as one sentence. Without the page's Markdown it has
/// to be short.
fn to_do_first(before: &[Before]) -> Option<String> {
    let mut named: Vec<String> = Vec::new();
    for one in before.iter().take(MOST_BEFORE) {
        let lines = one.text.lines().filter(|line| !is_fence(line));
        let text = shortened(&lines.collect::<Vec<_>>().join(" "), SHORT_BEFORE);
        let text = text.trim_end_matches('.');
        named.push(match one.issue {
            Some(issue) => format!("{text} (#{issue})"),
            None => text.to_owned(),
        });
    }
    match before.len().saturating_sub(MOST_BEFORE) {
        0 => {}
        more => named.push(format!("and {more} more")),
    }
    (!named.is_empty()).then(|| format!("Do this first: {}.", named.join("; ")))
}

/// The PRs that merged into a round's `branch`, the first on top, each with its issue. One may
/// belong to none: the owner can merge there too.
pub fn landings<'a>(snapshot: &'a Snapshot, branch: &str) -> Vec<(u64, &'a PullRequest)> {
    let prs = snapshot.prs.iter();
    let mut landed: Vec<(u64, &PullRequest)> = prs
        .filter(|pr| pr.state == PrState::Merged && pr.base_branch == branch)
        .flat_map(|pr| pr.closes.iter().map(move |issue| (*issue, pr)))
        .collect();
    landed.sort_by_key(|(issue, pr)| (pr.merged_at, *issue));
    landed
}

/// What the owner has to do before they merge `pr`: what the PRs of the issues in it say, which
/// are `landed` for a round's PR and none for another one, then what its own text says. The
/// block in that text only repeats the first.
pub fn before_merging(pr: &PullRequest, landed: &[(u64, &PullRequest)]) -> Vec<Before> {
    let of = |issue: Option<u64>, pr: &PullRequest| {
        let texts = pr_facts(&pr.body).before.into_iter();
        texts.map(move |text| Before { issue, text })
    };
    let landed = landed.iter().flat_map(|(issue, pr)| of(Some(*issue), pr));
    landed.chain(of(None, pr)).collect()
}

/// The title of a round's PR: its milestone's, with how much is in it while issues are missing.
pub fn round_title(milestone: &str, partial: Option<Partial>) -> String {
    match partial {
        Some(partial) => format!("{} ({partial})", clip(milestone, LONG_TITLE)),
        None => milestone.to_owned(),
    }
}

/// The text of a round's PR: `existing` with a new block of what is in the round and what is
/// not. The block closes the issues once the PR merges. `open` has why each one is not in it.
/// `no_checks`: GitHub runs no checks on PRs into the round's branch, as far as the driver saw.
/// `partial`: how much is in the round while issues of the milestone are missing. `gate`: the last
/// result of the project's gate command, of whose output nothing goes in. `changed`: the tests and
/// checks that the commits in the round changed.
///
/// What the owner has to do first stands on top, and is the last to be left out.
///
/// Titles and the texts of the issues' PRs are taken in, but nothing in them closes an issue,
/// ends the block or calls anybody.
pub fn round_body(
    existing: &str,
    landed: &[(&Issue, &PullRequest)],
    open: &[(&Issue, String)],
    no_checks: bool,
    partial: Option<Partial>,
    gate: Option<&GateRun>,
    changed: &[Changed],
) -> String {
    let mut block = String::from(BLOCK_BEGIN);
    if let Some(partial) = partial {
        let _ = write!(block, "\n**Partial:** {}.\n", partial.reason());
    }
    let mut before = String::new();
    let mut left_out = 0;
    for (issue, pr) in landed {
        for text in pr_facts(&pr.body).before {
            if before.len() > LONG_BLOCK {
                left_out += 1;
                continue;
            }
            let text = clip(&harmless(&text), LONG_BEFORE);
            let _ = writeln!(before, "- #{}: {text}", issue.number);
        }
    }
    if left_out > 0 {
        let _ = writeln!(before, "- {left_out} more: see the issues' PRs");
    }
    if !before.is_empty() {
        let _ = write!(block, "\n**Before merging**\n{before}");
    }
    block.push_str("\n**Issues**\n");
    for (issue, pr) in landed {
        let _ = writeln!(
            block,
            "- #{} {} (#{}, +{} −{} in {})",
            issue.number,
            harmless(&issue.title),
            pr.number,
            pr.additions,
            pr.deletions,
            match pr.changed_files {
                1 => "1 file".to_owned(),
                n => format!("{n} files"),
            },
        );
    }
    let unchecked = landed.iter().filter(|(_, pr)| pr.ci == CiStatus::None);
    let unchecked: Vec<String> = unchecked
        .map(|(issue, _)| format!("#{}", issue.number))
        .collect();
    if no_checks && !unchecked.is_empty() {
        let unchecked = unchecked.join(", ");
        let _ = writeln!(block, "\nNo checks ran on GitHub for {unchecked}.");
    }
    if let Some(gate) = gate {
        let _ = write!(block, "\n**Gate**\n- {}\n", gate_line(gate));
    }
    let mut decisions = String::new();
    let mut left_out = 0;
    for (issue, pr) in landed {
        for decision in pr_facts(&pr.body).decided {
            if block.len() + decisions.len() > LONG_BLOCK {
                left_out += 1;
                continue;
            }
            let text = clip(&harmless(&decision.text), LONG_DECISION);
            let _ = write!(decisions, "- #{}: {text}", issue.number);
            if let Some(undo) = &decision.undo {
                let _ = write!(
                    decisions,
                    " To undo: {}",
                    clip(&harmless(undo), LONG_DECISION)
                );
            }
            decisions.push('\n');
        }
    }
    if left_out > 0 {
        let _ = writeln!(decisions, "- {left_out} more: see the issues' PRs");
    }
    if !decisions.is_empty() {
        let _ = write!(block, "\n**Decided for you**\n{decisions}");
    }
    let changed = changed_checks(changed, LONG_BLOCK.saturating_sub(block.len()));
    if !changed.is_empty() {
        let _ = write!(block, "\n**Changed checks**\n{changed}");
    }
    if !open.is_empty() {
        block.push_str("\n**Not in it**\n");
        for (issue, why) in open {
            let title = harmless(&issue.title);
            let _ = writeln!(block, "- #{} {title}: {}", issue.number, harmless(why));
        }
    }
    block.push('\n');
    for (issue, _) in landed {
        let _ = writeln!(block, "Closes #{}", issue.number);
    }
    block.push_str(BLOCK_END);

    let begin = existing.find(BLOCK_BEGIN);
    let end = existing.rfind(BLOCK_END);
    match (begin, end) {
        (Some(begin), Some(end)) if begin < end => {
            let after = &existing[end + BLOCK_END.len()..];
            format!("{}{block}{after}", &existing[..begin])
        }
        _ => {
            // Half a block is none: somebody edited the text.
            let rest = existing.replace(BLOCK_BEGIN, "").replace(BLOCK_END, "");
            let rest = rest.trim();
            match rest.is_empty() {
                true => block,
                false => format!("{rest}\n\n{block}"),
            }
        }
    }
}

/// A line for each issue that changed tests or checks and one for the own work, each with the
/// pictures it changed below it. From the length `room` on it only counts files.
fn changed_checks(changed: &[Changed], room: usize) -> String {
    let mut list = String::new();
    let mut left_out = 0;
    for one in changed {
        let mut files = Vec::new();
        let mut pictures = String::new();
        let mut more = one.more;
        let mut length = list.len();
        for file in &one.files {
            if length > room {
                more += 1;
                continue;
            }
            let path = as_text(&file.path);
            let line = format!("{path} ({})", file.what);
            if let Some((before, after)) = &file.pictures {
                let picture = |address| format!("<img width=\"{PICTURE}\" src=\"{address}\">");
                let (before, after) = (picture(before), picture(after));
                let _ = writeln!(pictures, "  | {path}<br>{before} | <br>{after} |");
            }
            length = list.len() + pictures.len() + line.len();
            files.push(line);
        }
        if files.is_empty() {
            left_out += more;
            continue;
        }
        if more > 0 {
            files.push(format!("{more} more"));
        }
        let files = files.join(", ");
        let _ = match one.issue {
            Some(issue) => writeln!(list, "- #{issue}: {files}"),
            None => writeln!(list, "- Own work ({}): {files}", one.commits.join(", ")),
        };
        if !pictures.is_empty() {
            let _ = write!(list, "\n  | Before | After |\n  |---|---|\n{pictures}\n");
        }
    }
    if left_out > 0 {
        let _ = writeln!(
            list,
            "- {left_out} more: see the files of this pull request"
        );
    }
    list
}

/// The path of a file as Markdown shows it: a name like `__init__.py` is not bold.
fn as_text(path: &str) -> String {
    let path = harmless(path);
    let mut out = String::new();
    let mut before = None;
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        let is_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        let marks = match c {
            '_' => !is_word(before) || !is_word(chars.peek().copied()),
            _ => "\\`*[]<>~|&".contains(c),
        };
        if marks {
            out.push('\\');
        }
        out.push(c);
        before = Some(c);
    }
    out
}

/// "`ctest` passed on abc1234 after 12 min".
fn gate_line(gate: &GateRun) -> String {
    let command = clip(&harmless(&gate.command), LONG_COMMAND);
    // More than any in it, or it would end there.
    let mut ticks = "`".to_owned();
    while command.contains(&ticks) {
        ticks.push('`');
    }
    let command = match ticks.len() {
        1 => format!("`{command}`"),
        _ => format!("{ticks} {command} {ticks}"),
    };
    let how = match gate.passed() {
        true => "passed".to_owned(),
        false => format!("**failed** ({})", gate.failure()),
    };
    let head = gate.head.get(..7).unwrap_or(&gate.head);
    let took = lasted(gate.took.unwrap_or_default());
    format!("{command} {how} on {head} after {took}")
}

fn lasted(seconds: u64) -> String {
    match (seconds / 3600, seconds / 60 % 60) {
        (0, 0) => format!("{seconds} s"),
        (0, minutes) => format!("{minutes} min"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

/// `text` on one line, with nothing in it that GitHub or afterhours would act on. It reads the
/// same: only a sign without a width goes in.
pub fn harmless(text: &str) -> String {
    const NOTHING: char = '\u{2060}';
    let mut out = String::new();
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let word = mem::take(word);
        let mut chars = word.chars();
        if is_closing_word(&word)
            && let Some(first) = chars.next()
        {
            out.push(first);
            out.push(NOTHING);
        }
        out.push_str(chars.as_str());
    };
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for c in line.replace("<!--", "<!\u{2060}--").chars() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
            continue;
        }
        flush(&mut word, &mut out);
        out.push(c);
        if c == '@' {
            out.push(NOTHING);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn clip(text: &str, longest: usize) -> String {
    match text.char_indices().nth(longest) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Like [`clip`], for a sentence the owner reads as a whole: ends after a word, and never inside
/// `code`, which would lose its end and turn what follows into code.
fn shortened(text: &str, longest: usize) -> String {
    let Some((end, _)) = text.char_indices().nth(longest) else {
        return text.to_owned();
    };
    let mut kept = &text[..end];
    if let Some(space) = kept.rfind(' ') {
        kept = &kept[..space];
    }
    if kept.matches('`').count() % 2 == 1 {
        kept = &kept[..kept.rfind('`').unwrap_or(0)];
    }
    format!("{}…", kept.trim_end_matches([' ', ',', ';', ':', '.', '(']))
}

/// What the owner reads of a PR's text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// What stands before the first heading (Markdown).
    pub summary: Option<String>,
    /// The entries of **Before merging** (Markdown).
    pub before: Vec<String>,
    /// The entries of **Decided for you**.
    pub decided: Vec<Decision>,
    /// The section **Try it** (Markdown).
    pub try_it: Option<String>,
}

/// How the heading of what the owner has to do first begins, in lower case.
const BEFORE_MERGING: &str = "before merging";

/// Reads the text of a PR as the skills write it (see `plugin/skills/implement/SKILL.md`):
/// sections under `**Heading**` or `## Heading`. The block afterhours writes into a round's PR
/// is left out, like comments and the lines that close issues.
pub fn pr_facts(body: &str) -> Facts {
    let mut facts = Facts::default();
    let mut heading: Option<String> = None;
    let mut section = String::new();
    let mut fenced = false;
    let text = without_comments(&without_block(body));
    for line in text.lines() {
        if is_fence(line) {
            fenced = !fenced;
        }
        let before = before_heading(line).map(|rest| (BEFORE_MERGING.to_owned(), rest));
        match before.or_else(|| Some((heading_of(line)?, String::new()))) {
            Some((next, rest)) if !fenced => {
                facts.take(heading.as_deref(), &mem::take(&mut section));
                heading = Some(next);
                section = rest;
                section.push('\n');
            }
            _ if !fenced && (closes_only(line) || is_signature(line)) => {}
            _ => {
                section.push_str(line);
                section.push('\n');
            }
        }
    }
    facts.take(heading.as_deref(), &section);
    facts
}

impl Facts {
    fn take(&mut self, heading: Option<&str>, section: &str) {
        let text = section.trim();
        if text.is_empty() {
            return;
        }
        match heading {
            // The one without a heading: the first of all.
            None => self.summary = Some(text.to_owned()),
            Some(BEFORE_MERGING) => self.before.extend(things_to_do(text)),
            Some("decided for you") => self.decided.extend(decisions(text)),
            Some("try it") => self.try_it = Some(text.to_owned()),
            // A PR template begins with a heading of its own for the summary.
            Some("summary" | "what" | "description") if self.summary.is_none() => {
                self.summary = Some(text.to_owned());
            }
            Some(_) => {}
        }
    }
}

fn without_block(body: &str) -> String {
    match (body.find(BLOCK_BEGIN), body.rfind(BLOCK_END)) {
        (Some(begin), Some(end)) if begin < end => {
            format!("{}\n{}", &body[..begin], &body[end + BLOCK_END.len()..])
        }
        _ => body.to_owned(),
    }
}

fn without_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        rest = match rest[start..].find("-->") {
            Some(end) => &rest[start + end + "-->".len()..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// The heading a line is, in lower case: `## Try it`, `**Try it**` or `**Try it:**` alone on it.
fn heading_of(line: &str) -> Option<String> {
    let line = line.trim();
    let text = match line.strip_prefix('#') {
        Some(rest) => {
            let rest = rest.trim_start_matches('#');
            rest.starts_with(' ').then_some(rest)?
        }
        None => {
            let line = line.strip_suffix(':').unwrap_or(line);
            line.strip_prefix("**")?.strip_suffix("**")?
        }
    };
    let text = text.trim().trim_matches('*').trim_end_matches(':').trim();
    (!text.is_empty() && !text.contains("**")).then(|| text.to_lowercase())
}

/// What a line says after the heading **Before merging**, when it is that one. Sessions go on
/// behind it and write more into it, and nothing of that may get lost:
/// `**Before merging into main** (owner action)`, `**Before merging:** add the key`.
fn before_heading(line: &str) -> Option<String> {
    let line = line.trim();
    let (heading, rest) = match line.strip_prefix('#') {
        Some(rest) => (rest.trim_start_matches('#'), ""),
        None => line.strip_prefix("**")?.split_once("**")?,
    };
    let (heading, more) = heading.split_once(':').unwrap_or((heading, ""));
    let heading = heading.trim().trim_start_matches('*').to_lowercase();
    if !heading.starts_with(BEFORE_MERGING) {
        return None;
    }
    let rest = rest.trim_start_matches(':').trim();
    // A remark about the heading, such as whose job it is.
    let remark = rest.starts_with('(') && rest.ends_with(')');
    let rest = if remark { "" } else { rest };
    Some(
        format!("{} {rest}", more.trim_matches('*'))
            .trim()
            .to_owned(),
    )
}

/// Whether a line only says which issues the PR closes.
fn closes_only(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let closes = words.next().is_some_and(is_closing_word);
    closes
        && words.clone().next().is_some()
        && words.all(|word| {
            let word = word.trim_end_matches([',', '.']);
            word.starts_with('#') || word.eq_ignore_ascii_case("and") || is_closing_word(word)
        })
}

/// Whether a line only says that Claude Code wrote the PR, which a session puts at its end.
fn is_signature(line: &str) -> bool {
    line.trim_start().starts_with("\u{1f916} Generated with")
}

/// The entries of a list of decisions, each on one line.
fn decisions(text: &str) -> Vec<Decision> {
    let (_, entries) = entries(text);
    let line = |entry: &String| entry.lines().map(str::trim).collect::<Vec<_>>().join(" ");
    entries.iter().map(|entry| decision(&line(entry))).collect()
}

/// The entries of the section **Before merging**. What stands there without a list is one too,
/// and one with a tick is done.
fn things_to_do(text: &str) -> impl Iterator<Item = String> {
    let (first, entries) = entries(text);
    let all = first.into_iter().chain(entries);
    all.filter(|entry| !entry.starts_with("[x] ") && !entry.starts_with("[X] "))
        .map(|entry| entry.trim_start_matches("[ ] ").to_owned())
}

/// What a line has behind the mark of a list's entry, when it begins with one.
fn item_of(line: &str) -> Option<&str> {
    let marks = ["- ", "* ", "+ "];
    let item = marks.iter().find_map(|mark| line.strip_prefix(mark));
    item.or_else(|| {
        let (number, item) = line.split_once(". ")?;
        number.parse::<u32>().is_ok().then_some(item)
    })
}

/// Whether code begins or ends with this line. An entry of a list may begin with code.
fn is_fence(line: &str) -> bool {
    let line = line.trim_start();
    let line = item_of(line).unwrap_or(line).trim_start();
    // Else it is code within a line.
    let opens = !line.trim_start_matches('`').contains('`');
    line.starts_with("~~~") || line.starts_with("```") && opens
}

/// The text in front of a list, and the list's entries. One may go on over several lines, of
/// which only those of code stay lines: a command is copied as it stands. An entry that only
/// says that there is nothing is none.
fn entries(text: &str) -> (Option<String>, Vec<String>) {
    let indent = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let mut entries: Vec<String> = vec![String::new()];
    // How far the code around this line is indented.
    let mut code: Option<usize> = None;
    for line in text.lines() {
        let fence = is_fence(line);
        let item = item_of(line).filter(|_| code.is_none());
        match (item, entries.last_mut()) {
            (Some(item), _) => entries.push(item.trim().to_owned()),
            (None, Some(entry)) if fence || code.is_some() => {
                let own = indent(line);
                entry.push('\n');
                entry.push_str(line[code.unwrap_or(own).min(own)..].trim_end());
            }
            (None, Some(entry)) if !line.trim().is_empty() => {
                let after_code = entry.lines().last().is_some_and(is_fence);
                entry.push(if after_code { '\n' } else { ' ' });
                entry.push_str(line.trim());
            }
            _ => {}
        }
        if fence {
            code = match code {
                Some(_) => None,
                None => Some(line.len() - item.map_or(line.len() - indent(line), str::len)),
            };
        }
    }
    let first = entries.remove(0).trim().to_owned();
    let none = |entry: &String| {
        let entry = entry.trim_end_matches('.').to_lowercase();
        entry.is_empty() || matches!(entry.as_str(), "none" | "nothing" | "n/a")
    };
    entries.retain(|entry| !none(entry));
    (Some(first).filter(|first| !none(first)), entries)
}

/// `<choice>. To undo: <where>`.
fn decision(entry: &str) -> Decision {
    const UNDO: &str = "to undo:";
    // Not on a lower-case copy: its positions may be others.
    let at = entry.char_indices().map(|(at, _)| at).find(|at| {
        let word = entry.get(*at..at + UNDO.len());
        word.is_some_and(|word| word.eq_ignore_ascii_case(UNDO))
    });
    let (text, undo) = match at {
        Some(at) => (&entry[..at], Some(entry[at + UNDO.len()..].trim())),
        None => (entry, None),
    };
    Decision {
        issue: None,
        text: text.trim().trim_end_matches('*').trim_end().to_owned(),
        undo: undo
            .map(|undo| undo.trim_start_matches('*').trim_start().to_owned())
            .filter(|undo| !undo.is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::ChangedFile;
    use crate::github::closing_numbers;
    use crate::github::fake::{green_pr, issue, snapshot};
    use crate::state::{Approval, Kept, Round};

    const ROUND: &str = "milestone/m1";

    /// Issue 1 with a PR into its round that afterhours finished.
    fn finished() -> (Issue, PullRequest, StepRecord) {
        let mut issue = issue(1, "owner");
        issue.target = ROUND.to_owned();
        let pr = PullRequest {
            base_branch: ROUND.to_owned(),
            ..green_pr(9)
        };
        let step = StepRecord {
            id: 3,
            issue: 1,
            step: Step::Ci,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: Some(pr.head_branch.clone()),
            started_at: 10,
            ended_at: Some(20),
            outcome: Some(Outcome::Done),
            talked_to: None,
            gate: None,
        };
        (issue, pr, step)
    }

    fn grounds(last: &StepRecord) -> Grounds<'_> {
        Grounds {
            owner: "Owner",
            round: true,
            last: Some(last),
            approved: false,
            no_checks: false,
        }
    }

    fn look(landing: &Landing) -> &str {
        match landing {
            Landing::Look(reason) => reason,
            other => panic!("expected the owner's turn, got {other:?}"),
        }
    }

    #[test]
    fn a_finished_pr_lands_in_its_round() {
        let (issue, pr, last) = finished();
        assert_eq!(land_gate(&issue, &pr, &grounds(&last)), Landing::Land);
    }

    #[test]
    fn a_pr_into_the_default_branch_never_lands_by_itself() {
        let (mut issue, mut pr, last) = finished();
        issue.target = "main".to_owned();
        pr.base_branch = "main".to_owned();
        for approved in [false, true] {
            let grounds = Grounds {
                round: false,
                approved,
                ..grounds(&last)
            };
            assert!(matches!(land_gate(&issue, &pr, &grounds), Landing::Wait(_)));
            // They cannot merge a draft, and nothing else would tell them that it is one.
            let draft = PullRequest {
                draft: true,
                ..pr.clone()
            };
            let landing = land_gate(&issue, &draft, &grounds);
            assert_eq!(look(&landing), "Its PR is a draft");
        }
    }

    #[test]
    fn a_step_that_failed_or_was_stopped_is_never_landed_over() {
        let (issue, pr, last) = finished();
        let mut bad = Vec::new();
        for outcome in [
            Some(Outcome::Failed),
            Some(Outcome::Killed),
            Some(Outcome::Stopped),
            None,
        ] {
            bad.push(StepRecord {
                outcome,
                ..last.clone()
            });
        }
        bad.push(StepRecord {
            step: Step::Implement,
            ..last.clone()
        });
        bad.push(StepRecord {
            branch: Some("other".to_owned()),
            ..last.clone()
        });
        for last in &bad {
            let grounds = Grounds {
                approved: true,
                ..grounds(last)
            };
            let landing = land_gate(&issue, &pr, &grounds);
            assert!(matches!(landing, Landing::Wait(_)), "{last:?}");
        }
    }

    #[test]
    fn a_finished_issue_whose_pr_comes_from_another_branch_is_the_owners_turn() {
        let (mut issue, pr, last) = finished();
        issue.assignees = vec!["owner".to_owned()];
        issue.pull_requests = vec![pr.clone()];
        let kept = Kept {
            rounds: vec![Round::new("M1", ROUND, 1)],
            ..Kept::default()
        };
        let read = snapshot(vec![issue.clone()], vec![pr.clone()]);
        let gate = |steps: &[&StepRecord]| {
            let log = steps.iter().map(|&on| (on.issue, on.clone())).collect();
            let scene = Scene {
                snapshot: &read,
                kept: &kept,
                owner: "owner",
                log: &log,
                busy: &[],
            };
            gate_for(&issue, &pr, &scene)
        };
        assert_eq!(gate(&[&last]), Landing::Land);
        let elsewhere = StepRecord {
            branch: Some("issue/1".to_owned()),
            ..last.clone()
        };
        let reason = format!(
            "Its PR #9 comes from the branch `{}`, not from its worktree's `issue/1`",
            pr.head_branch
        );
        assert_eq!(look(&gate(&[&elsewhere])), reason);
        // One that did not get that far waits for something else, and one that another issue's
        // sessions made is that one's.
        let failed = StepRecord {
            outcome: Some(Outcome::Failed),
            ..elsewhere.clone()
        };
        let other = StepRecord { issue: 2, ..last };
        for steps in [vec![&failed], vec![&elsewhere, &other], Vec::new()] {
            assert!(matches!(gate(&steps), Landing::Wait(_)), "{steps:?}");
        }
    }

    #[test]
    fn a_pr_that_changed_since_the_look_does_not_land() {
        let (_, pr, _) = finished();
        let same = PrNow {
            state: PrState::Open,
            base_branch: ROUND.to_owned(),
            head_commit: pr.head_commit.clone(),
            head_parents: Vec::new(),
        };
        assert!(still_lands(&pr, &same, None, "main"));
        for change in [
            (|now| now.state = PrState::Merged) as fn(&mut PrNow),
            |now| now.head_commit = "other".to_owned(),
            |now| now.base_branch = "main".to_owned(),
            |now| now.base_branch = "milestone/m2".to_owned(),
        ] {
            let mut now = same.clone();
            change(&mut now);
            assert!(!still_lands(&pr, &now, None, "main"), "{now:?}");
        }
        // Whatever the rest says.
        assert!(!still_lands(&pr, &same, None, ROUND));
    }

    #[test]
    fn nothing_lands_in_a_round_whose_own_pr_has_merged() {
        let (_, pr, _) = finished();
        let now = PrNow {
            state: PrState::Open,
            base_branch: ROUND.to_owned(),
            head_commit: pr.head_commit.clone(),
            head_parents: Vec::new(),
        };
        // The owner may close it: what landed stays, and the milestone goes on with a new one.
        for (state, lands) in [
            (PrState::Open, true),
            (PrState::Closed, true),
            (PrState::Merged, false),
        ] {
            let round = PrNow {
                state,
                base_branch: "main".to_owned(),
                head_commit: "r1".to_owned(),
                head_parents: Vec::new(),
            };
            assert_eq!(still_lands(&pr, &now, Some(&round), "main"), lands);
        }
    }

    #[test]
    fn only_a_merge_of_the_base_into_the_old_head_is_an_update() {
        let made_from = |parents: &[&str]| PrNow {
            state: PrState::Open,
            base_branch: ROUND.to_owned(),
            head_commit: "new".to_owned(),
            head_parents: parents.iter().map(|&on| on.to_owned()).collect(),
        };
        assert!(is_update(&made_from(&["old", "base"]), "old", "base"));
        for parents in [
            &["old"] as &[&str],
            &["old", "another"],
            &["another", "base"],
            &["base", "old"],
            &["old", "base", "third"],
            &[],
        ] {
            assert!(
                !is_update(&made_from(parents), "old", "base"),
                "{parents:?}"
            );
        }
    }

    #[test]
    fn a_pr_that_afterhours_did_not_review_does_not_land() {
        let (issue, pr, last) = finished();
        let unknown = Grounds {
            last: None,
            ..grounds(&last)
        };
        assert!(matches!(land_gate(&issue, &pr, &unknown), Landing::Wait(_)));
    }

    #[test]
    fn a_comment_by_someone_else_is_the_owners_turn() {
        let (mut issue, mut pr, last) = finished();
        issue.comment_authors = vec!["OWNER".to_owned()];
        issue.comment_count = 1;
        assert_eq!(land_gate(&issue, &pr, &grounds(&last)), Landing::Land);
        issue.comment_authors.push("eve".to_owned());
        issue.comment_count = 2;
        let landing = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(look(&landing), "eve commented on the issue");
        pr.comment_authors = vec!["bob".to_owned(), "Eve".to_owned()];
        let landing = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(look(&landing), "eve, bob commented, also on the issue");
        issue.comment_authors.clear();
        issue.comment_count = 0;
        let landing = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(look(&landing), "bob, Eve commented", "on the PR too");
    }

    /// Also one whose threads a session resolved, or who only answered in a thread.
    #[test]
    fn a_review_by_someone_else_is_the_owners_turn() {
        let (mut issue, mut pr, last) = finished();
        pr.reviewers = vec!["owner".to_owned(); 200];
        let landing = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(landing, Landing::Land, "the sessions' own reviews");
        pr.reviewers.push("eve".to_owned());
        let landing = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(look(&landing), "eve commented");
        issue.comment_authors = vec!["Eve".to_owned()];
        issue.comment_count = 1;
        let landing = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(look(&landing), "Eve commented, also on the issue");
    }

    #[test]
    fn comments_afterhours_cannot_read_are_the_owners_turn() {
        let (mut issue, mut pr, last) = finished();
        issue.comment_authors = vec!["owner".to_owned(); 100];
        issue.comment_count = 101;
        let more = "It has more comments than afterhours reads";
        assert_eq!(look(&land_gate(&issue, &pr, &grounds(&last))), more);
        issue.comment_count = 100;
        assert_eq!(land_gate(&issue, &pr, &grounds(&last)), Landing::Land);
        pr.comment_authors = vec!["owner".to_owned(); 100];
        assert_eq!(look(&land_gate(&issue, &pr, &grounds(&last))), more);
    }

    #[test]
    fn findings_the_review_left_open_are_the_owners_turn() {
        let (issue, mut pr, last) = finished();
        pr.unresolved_threads = 1;
        let one = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(look(&one), "The review left one finding open");
        pr.unresolved_threads = 3;
        let three = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(look(&three), "The review left 3 findings open");
    }

    #[test]
    fn a_pr_by_someone_else_or_changed_in_a_talk_is_the_owners_turn() {
        let (issue, mut pr, mut last) = finished();
        last.talked_to = Some("s".to_owned());
        let talked = land_gate(&issue, &pr, &grounds(&last));
        assert_eq!(look(&talked), "You talked to its session after the review");
        pr.author = Some("eve".to_owned());
        assert_eq!(
            look(&land_gate(&issue, &pr, &grounds(&last))),
            "Its PR is by eve"
        );
    }

    #[test]
    fn what_the_owner_approved_lands_as_it_is() {
        let (mut issue, mut pr, mut last) = finished();
        issue.comment_authors = vec!["eve".to_owned()];
        issue.comment_count = 7;
        pr.unresolved_threads = 2;
        last.talked_to = Some("s".to_owned());
        let approved = |last| Grounds {
            approved: true,
            ..grounds(last)
        };
        assert_eq!(land_gate(&issue, &pr, &approved(&last)), Landing::Land);
        pr.ci = CiStatus::Failure;
        assert_eq!(
            land_gate(&issue, &pr, &approved(&last)),
            Landing::Checks,
            "but not on red checks"
        );
        pr.draft = true;
        assert_eq!(
            look(&land_gate(&issue, &pr, &approved(&last))),
            "Its PR is a draft"
        );
    }

    #[test]
    fn the_owners_word_does_not_cover_what_somebody_says_after_it() {
        let (mut issue, mut pr, last) = finished();
        issue.comment_authors = vec!["bob".to_owned()];
        issue.comment_count = 1;
        pr.unresolved_threads = 1;
        let word = Approval {
            head: pr.head_commit.clone(),
            said: said(&issue, &pr, "owner"),
        };
        let kept = Kept {
            rounds: vec![Round::new("M1", ROUND, 1)],
            approved: [(pr.number, word)].into(),
            ..Kept::default()
        };
        let gate = |issue: &Issue, pr: &PullRequest| {
            let read = snapshot(vec![issue.clone()], vec![pr.clone()]);
            let scene = Scene {
                snapshot: &read,
                kept: &kept,
                owner: "owner",
                log: &[(issue.number, last.clone())].into(),
                busy: &[],
            };
            gate_for(issue, pr, &scene)
        };
        assert_eq!(gate(&issue, &pr), Landing::Land);

        let mut later = issue.clone();
        later.comment_authors.push("Owner".to_owned());
        later.comment_count = 2;
        let mut resolved = pr.clone();
        resolved.unresolved_threads = 0;
        assert_eq!(gate(&later, &resolved), Landing::Land, "the owner's own");

        later.comment_authors.push("eve".to_owned());
        later.comment_count = 3;
        assert_eq!(look(&gate(&later, &pr)), "bob, eve commented on the issue");
        type Change = fn(&mut PullRequest);
        let both = "bob commented, also on the issue";
        for (change, reason) in [
            ((|pr| pr.reviewers.push("bob".to_owned())) as Change, both),
            (|pr| pr.comment_authors.push("bob".to_owned()), both),
            (|pr| pr.unresolved_threads = 2, "bob commented on the issue"),
        ] {
            let mut pr = pr.clone();
            change(&mut pr);
            assert_eq!(look(&gate(&issue, &pr)), reason);
        }
    }

    #[test]
    fn a_pr_lands_only_on_green_checks_or_where_there_are_none() {
        let (issue, mut pr, last) = finished();
        for ci in [CiStatus::Failure, CiStatus::Pending, CiStatus::None] {
            pr.ci = ci;
            assert_eq!(land_gate(&issue, &pr, &grounds(&last)), Landing::Checks);
        }
        let none = Grounds {
            no_checks: true,
            ..grounds(&last)
        };
        assert_eq!(land_gate(&issue, &pr, &none), Landing::Land);
        pr.ci = CiStatus::Failure;
        assert_eq!(land_gate(&issue, &pr, &none), Landing::Checks);
    }

    #[test]
    fn a_pr_that_is_behind_or_conflicts_is_put_right_first() {
        let (issue, pr, last) = finished();
        let with = |merge_state, behind, ci| PullRequest {
            merge_state,
            behind,
            ci,
            ..pr.clone()
        };
        let green = CiStatus::Success;
        for (pr, expected) in [
            (
                with(MergeState::Clean, Some(2), green),
                Landing::UpdateBranch,
            ),
            (with(MergeState::Behind, None, green), Landing::UpdateBranch),
            (
                with(MergeState::Dirty, Some(2), CiStatus::None),
                Landing::Conflict,
            ),
            (with(MergeState::Dirty, Some(2), green), Landing::Conflict),
            (
                with(MergeState::Unknown, Some(0), green),
                Landing::Undecided,
            ),
            (with(MergeState::Clean, None, green), Landing::Undecided),
            (with(MergeState::HasHooks, Some(0), green), Landing::Land),
        ] {
            assert_eq!(land_gate(&issue, &pr, &grounds(&last)), expected, "{pr:?}");
        }
        let blocked = with(MergeState::Blocked, Some(0), green);
        assert!(look(&land_gate(&issue, &blocked, &grounds(&last))).contains("blocks the merge"));
    }

    #[test]
    fn a_pr_into_another_branch_or_with_a_question_does_not_land() {
        let (mut issue, mut pr, last) = finished();
        pr.base_branch = "milestone/other".to_owned();
        assert!(matches!(
            land_gate(&issue, &pr, &grounds(&last)),
            Landing::Wait(_)
        ));
        pr.base_branch = ROUND.to_owned();
        issue.labels = vec!["Needs-Design".to_owned()];
        assert!(matches!(
            land_gate(&issue, &pr, &grounds(&last)),
            Landing::Wait(_)
        ));
    }

    #[test]
    fn the_owner_merges_what_they_saw() {
        let pr = green_pr(9);
        assert_eq!(
            owner_gate(&pr, "abc123", &[], None, false),
            OwnerMerge::Merge
        );
        let refused = |pr: &PullRequest, head: &str| match owner_gate(pr, head, &[], None, true) {
            OwnerMerge::Refuse(text) => text,
            other => panic!("{other:?}"),
        };
        assert!(refused(&pr, "older").starts_with("It changed since you looked"));
        for state in [PrState::Closed, PrState::Merged] {
            refused(
                &PullRequest {
                    state,
                    ..pr.clone()
                },
                "abc123",
            );
        }
        let draft = PullRequest {
            draft: true,
            ..pr.clone()
        };
        refused(&draft, "abc123");
        let dirty = PullRequest {
            merge_state: MergeState::Dirty,
            ..pr.clone()
        };
        assert_eq!(refused(&dirty, "abc123"), "It conflicts with main.");
    }

    #[test]
    fn the_owner_confirms_open_threads_and_checks_that_did_not_pass() {
        let mut pr = green_pr(9);
        pr.unresolved_threads = 2;
        for (ci, says) in [
            (CiStatus::Success, "2 review threads are open."),
            (
                CiStatus::Failure,
                "Its checks failed. 2 review threads are open.",
            ),
            (
                CiStatus::Pending,
                "Its checks still run. 2 review threads are open.",
            ),
            (
                CiStatus::None,
                "No checks ran on it. 2 review threads are open.",
            ),
        ] {
            pr.ci = ci;
            let gate = owner_gate(&pr, "abc123", &[], None, false);
            assert_eq!(gate, OwnerMerge::Confirm(says.to_owned()));
            assert_eq!(
                owner_gate(&pr, "abc123", &[], None, true),
                OwnerMerge::Merge
            );
        }
    }

    #[test]
    fn the_owner_confirms_what_others_said() {
        let mut issue = issue(1, "owner");
        let mut pr = green_pr(9);
        pr.comment_authors = vec!["owner".to_owned()];
        assert_eq!(said_by_others(&[&issue], &pr, "Owner"), None);
        issue.comment_count = 1;
        let unread = said_by_others(&[&issue], &pr, "Owner");
        assert!(unread.is_some_and(|said| said.contains("more comments")));
        pr.reviewers = vec!["eve".to_owned()];
        pr.unresolved_threads = 1;
        let said = said_by_others(&[], &pr, "Owner");
        assert_eq!(
            owner_gate(&pr, "abc123", &[], said.clone(), false),
            OwnerMerge::Confirm("One review thread is open. eve commented.".to_owned())
        );
        assert_eq!(
            owner_gate(&pr, "abc123", &[], said, true),
            OwnerMerge::Merge
        );
    }

    #[test]
    fn the_owner_confirms_what_has_to_be_done_before_the_merge() {
        let before = |issue, text: &str| Before {
            issue,
            text: text.to_owned(),
        };
        let secret = before(Some(7), "Add the secret SMTP_KEY to the settings.");
        let mut pr = green_pr(9);
        let asked = |pr: &PullRequest, before: &[Before]| match owner_gate(
            pr, "abc123", before, None, false,
        ) {
            OwnerMerge::Confirm(text) => text,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            asked(&pr, std::slice::from_ref(&secret)),
            "Do this first: Add the secret SMTP_KEY to the settings (#7)."
        );
        pr.ci = CiStatus::None;
        let long = before(None, &"x".repeat(900));
        let many = [
            secret.clone(),
            before(Some(8), "Push `a1b2` to samples"),
            long,
            secret.clone(),
            secret,
        ];
        let text = asked(&pr, &many);
        assert!(
            text.starts_with(
                "Do this first: Add the secret SMTP_KEY to the settings (#7); Push `a1b2` to \
                 samples (#8); xxx"
            ),
            "{text}"
        );
        assert!(
            text.ends_with("x…; and 2 more. No checks ran on it."),
            "{text}"
        );
        assert!(text.len() < 500);
        assert_eq!(
            owner_gate(&pr, "abc123", &many, None, true),
            OwnerMerge::Merge,
            "they have read it"
        );
    }

    #[test]
    fn a_long_step_before_the_merge_ends_after_a_word_and_outside_of_code() {
        assert_eq!(shortened("Add the secret", 20), "Add the secret");
        assert_eq!(
            shortened("Add the secret key, then push", 21),
            "Add the secret key…"
        );
        assert_eq!(shortened("Add the key, then push it", 13), "Add the key…");
        assert_eq!(
            shortened("Upload it with `bash publish.sh --now` first", 30),
            "Upload it with…"
        );
        assert_eq!(
            shortened("Push `a` and `b` to samples", 20),
            "Push `a` and `b` to…"
        );
        assert_eq!(shortened(&"ü".repeat(9), 5), "üüüüü…");
    }

    const PR_BODY: &str = "Adds the picker. It takes issues in order.\n\
        \n\
        **Changes**\n\
        - `picker.rs`: the rules\n\
        \n\
        **Decided for you**\n\
        - Ties go to the lowest number, since\n\
          the issue did not say. To undo: `choose` in `picker.rs`\n\
        - No config field\n\
        \n\
        **Try it**\n\
        ```\n\
        # not a heading\n\
        cargo run\n\
        ```\n\
        \n\
        **Notes**\n\
        - Filed #40\n\
        \n\
        Closes #7\n";

    #[test]
    fn the_text_of_a_pr_says_what_was_decided_and_how_to_try_it() {
        let facts = pr_facts(PR_BODY);
        assert_eq!(
            facts.summary.as_deref(),
            Some("Adds the picker. It takes issues in order.")
        );
        let decided = [
            Decision {
                issue: None,
                text: "Ties go to the lowest number, since the issue did not say.".to_owned(),
                undo: Some("`choose` in `picker.rs`".to_owned()),
            },
            Decision {
                issue: None,
                text: "No config field".to_owned(),
                undo: None,
            },
        ];
        assert_eq!(facts.decided, decided);
        assert_eq!(
            facts.try_it.as_deref(),
            Some("```\n# not a heading\ncargo run\n```")
        );
    }

    #[test]
    fn who_wrote_a_pr_is_no_part_of_its_last_section() {
        let signature = "\u{1f916} Generated with [Claude Code](https://claude.com/claude-code)";
        let facts = pr_facts(&format!("**Try it**\n- Run it\n\n{signature}\n"));
        assert_eq!(facts.try_it.as_deref(), Some("- Run it"));
        let facts = pr_facts(&format!(
            "**Decided for you**\n- A. To undo: b\n\n{signature}\n"
        ));
        assert_eq!(facts.decided[0].undo.as_deref(), Some("b"));
        assert_eq!(pr_facts(signature), Facts::default());
    }

    #[test]
    fn other_ways_to_write_the_headings_are_read_too() {
        let body = "## Summary\nShort.\n\n### Decided for you:\n* A. **To undo:** b\n* None.\n\n\
                    **Try it:**\nRun it\n\nFixes #7, closes #8\n";
        let facts = pr_facts(body);
        assert_eq!(facts.summary.as_deref(), Some("Short."));
        assert_eq!(facts.decided.len(), 1);
        assert_eq!(facts.decided[0].text, "A.");
        assert_eq!(facts.decided[0].undo.as_deref(), Some("b"));
        assert_eq!(facts.try_it.as_deref(), Some("Run it"));
        assert_eq!(pr_facts(""), Facts::default());
        assert_eq!(pr_facts("Closes #7"), Facts::default());
        assert_eq!(
            pr_facts("**Decided for you**\n- ünïcödé to undö")
                .decided
                .len(),
            1
        );
    }

    #[test]
    fn a_numbered_list_of_decisions_is_read_too() {
        let facts = pr_facts("**Decided for you**\n1. A. To undo: b\n2. C\n");
        let texts: Vec<&str> = facts.decided.iter().map(|one| one.text.as_str()).collect();
        assert_eq!(texts, ["A.", "C"]);
    }

    /// The ways in which sessions wrote it in real PRs.
    #[test]
    fn what_has_to_be_done_before_the_merge_is_read_however_it_is_written() {
        let read = |body: &str| pr_facts(body).before;
        for body in [
            "Adds mail.\n\n**Before merging**\n- Add the key.\n\n**Changes**\n- mail\n\nCloses #1",
            "**Before merging into main** (owner action)\n- Add the key.",
            "Adds mail.\n\n**Before merging:** Add the key.\n\n**Notes**\n- none",
            "**Before merging**: Add the key.",
            "**Before merging:**\nAdd\nthe key.",
            "## Before merging\n\n1. Add the key.",
            "### Before merging: Add the key.",
            "**Before merging**\n- [ ] Add the key.\n- [x] Nothing else, this is done",
        ] {
            assert_eq!(read(body), ["Add the key."], "{body}");
        }
        let two = "**Before merging**\nIn this order:\n- Add the key,\n  then `a: b`.\n* Push it.";
        assert_eq!(
            read(two),
            ["In this order:", "Add the key, then `a: b`.", "Push it."]
        );
        for body in [
            "**Before merging**\n- None.\n",
            "**Before merging**\n\n**Changes**\n- a",
            "What I did before merging the default branch.",
            "```\n**Before merging**\n- Add the key.\n```",
        ] {
            assert_eq!(read(body), Vec::<String>::new(), "{body}");
        }
        let facts = pr_facts("Adds mail.\n\n**Before merging:** Add the key.");
        assert_eq!(facts.summary.as_deref(), Some("Adds mail."));
    }

    #[test]
    fn the_headings_the_skills_ask_for_are_the_ones_that_are_read() {
        for skill in ["implement", "finish"] {
            let path = crate::plugin::source_dir().join(format!("skills/{skill}/SKILL.md"));
            let text = std::fs::read_to_string(path).unwrap();
            let blocks = text.split("```").skip(1).step_by(2);
            let mut bodies = blocks.filter(|block| block.contains("**Try it**"));
            // In the skill it is part of a list.
            let body = bodies.next().unwrap().replace("\n  ", "\n");
            let facts = pr_facts(&body);
            assert_eq!(facts.before.len(), 1, "{skill}");
            assert_eq!(facts.decided.len(), 1, "{skill}");
            assert!(facts.decided[0].undo.is_some(), "{skill}");
            assert!(facts.summary.is_some() && facts.try_it.is_some(), "{skill}");
        }
    }

    fn landed(number: u64, title: &str, body: &str) -> (Issue, PullRequest) {
        let mut issue = issue(number, "owner");
        issue.title = title.to_owned();
        let pr = PullRequest {
            body: body.to_owned(),
            ..green_pr(number + 10)
        };
        (issue, pr)
    }

    #[test]
    fn the_rounds_pr_says_what_is_in_it_and_closes_the_issues() {
        let (seven, pr) = landed(7, "Picker", PR_BODY);
        let (eight, other) = landed(8, "Docs", "");
        let nine = issue(9, "owner");
        let body = round_body(
            "",
            &[(&seven, &pr), (&eight, &other)],
            &[(&nine, "Waits for your answer".to_owned())],
            false,
            None,
            None,
            &[],
        );
        assert!(
            body.contains("- #7 Picker (#17, +10 −2 in 3 files)"),
            "{body}"
        );
        assert!(body.contains("- #7: Ties go to the lowest number"));
        assert!(body.contains("To undo: `choose` in `picker.rs`"));
        assert!(body.contains("- #9 Issue 9: Waits for your answer"));
        assert_eq!(closing_numbers(&body), [7, 8].into());
    }

    #[test]
    fn a_partial_rounds_pr_says_so_in_its_title_and_before_anything_else() {
        let partial = Some(Partial { landed: 4, all: 12 });
        let (seven, pr) = landed(7, "Mail", "**Before merging**\n- add the key");
        let body = round_body("Mine.", &[(&seven, &pr)], &[], false, partial, None, &[]);
        let begin = format!(
            "{BLOCK_BEGIN}\n**Partial:** 4 of 12 issues are in it.\n\n**Before merging**\n- #7: add"
        );
        assert!(body.contains(&begin), "{body}");
        // Once it is complete the line goes, and what stands around the block stays.
        let whole = round_body(&body, &[(&seven, &pr)], &[], false, None, None, &[]);
        assert!(!whole.contains("Partial"), "{whole}");
        assert!(whole.starts_with("Mine."), "{whole}");

        assert_eq!(round_title("M1", partial), "M1 (4 of 12 issues)");
        assert_eq!(round_title("M1", None), "M1");
        let long = round_title(&"x".repeat(255), partial);
        assert!(long.chars().count() <= 256 && long.ends_with("… (4 of 12 issues)"));
    }

    #[test]
    fn what_the_owner_has_to_do_first_stands_on_top_of_the_block() {
        let decided = format!("**Decided for you**\n{}", "- a choice\n".repeat(9_000));
        let add = "**Before merging**\n- Fixes #99: add the key for @someone.";
        let (seven, pr) = landed(7, "Mail", &format!("{decided}\n\n{add}"));
        let push = format!("push {} `git push`", "x".repeat(900));
        let last = format!("{decided}\n\n**Before merging**\n- {push}");
        let (eight, other) = landed(8, "Samples", &last);
        let body = round_body(
            "",
            &[(&seven, &pr), (&eight, &other)],
            &[],
            false,
            None,
            None,
            &[],
        );
        let shown = body.replace('\u{2060}', "");
        let begin = format!(
            "{BLOCK_BEGIN}\n**Before merging**\n- #7: Fixes #99: add the key for @someone.\n\
             - #8: {push}\n\n**Issues**\n"
        );
        assert!(shown.starts_with(&begin), "{}", &shown[..2_000]);
        assert!(
            body.contains("more: see the issues' PRs"),
            "choices go first"
        );
        assert_eq!(closing_numbers(&body), [7, 8].into());
        assert!(!body.contains("@someone"));

        // More of it than GitHub takes.
        let lots = format!("**Before merging**\n{}", format!("- {push}\n").repeat(100));
        let (nine, lots) = landed(9, "Lots", &lots);
        let body = round_body("", &[(&nine, &lots)], &[], false, None, None, &[]);
        assert!(body.chars().count() < 60_000, "{}", body.len());
        assert!(body.contains("more: see the issues' PRs"));
    }

    #[test]
    fn what_the_owner_has_to_do_first_comes_from_the_issues_and_the_text_above_the_block() {
        let (seven, pr) = landed(7, "Mail", "**Before merging**\n- Add the key.");
        let own = "**Before merging**\n- Restart the server.\n\n**Tested**\n- all";
        let round = PullRequest {
            body: round_body(own, &[(&seven, &pr)], &[], false, None, None, &[]),
            ..green_pr(20)
        };
        assert_eq!(round.body.matches("Add the key").count(), 1);
        let before = |issue, text: &str| Before {
            issue,
            text: text.to_owned(),
        };
        assert_eq!(
            before_merging(&round, &[(7, &pr)]),
            [
                before(Some(7), "Add the key."),
                before(None, "Restart the server.")
            ]
        );
        assert_eq!(before_merging(&pr, &[]), [before(None, "Add the key.")]);
    }

    #[test]
    fn commands_the_owner_has_to_run_keep_their_lines() {
        let body = "**Before merging**\n- Add the keys to\n  the repository:\n\n  ```sh\n  \
                    gh secret set A <<END\n    a\n\n  - b\n  END\n  ```\n  Then run it\n  \
                    once.\n- ```\n  git push\n  ```\n- Restart.\n\nCloses #7";
        let (_, pr) = landed(7, "Mail", body);
        let before = before_merging(&pr, &[]);
        let texts: Vec<&str> = before.iter().map(|one| one.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Add the keys to the repository:\n```sh\ngh secret set A <<END\n  a\n\n- b\n\
                 END\n```\nThen run it once.",
                "```\ngit push\n```",
                "Restart."
            ]
        );
        // The question before the merge is one sentence.
        let OwnerMerge::Confirm(asked) = owner_gate(&green_pr(9), "abc123", &before, None, false)
        else {
            panic!("it needs something first");
        };
        assert!(!asked.contains('\n'), "{asked}");
        assert!(asked.contains("Then run it once"), "{asked}");
        // A choice is one, too.
        let decided = pr_facts("**Decided for you**\n- Use:\n  ```\n  a\n  ```\n  To undo: b");
        assert_eq!(decided.decided[0].text, "Use: ``` a ```");
        assert_eq!(decided.decided[0].undo.as_deref(), Some("b"));
    }

    #[test]
    fn the_rounds_pr_says_which_issues_landed_without_checks() {
        let (seven, mut pr) = landed(7, "Mail", "");
        let (eight, other) = landed(8, "Docs", "");
        pr.ci = CiStatus::None;
        let body = |no_checks| {
            let landed = [(&seven, &pr), (&eight, &other)];
            round_body("", &landed, &[], no_checks, None, None, &[])
        };
        assert!(body(true).contains("\n\nNo checks ran on GitHub for #7.\n"));
        assert!(!body(false).contains("No checks"), "GitHub does run them");
    }

    #[test]
    fn the_rounds_pr_says_how_the_gate_went() {
        let (seven, pr) = landed(7, "Picker", "**Decided for you**\n- Took A. To undo: B");
        let mut gate = GateRun {
            command: "ctest --preset all".to_owned(),
            head: "0123456789abcdef".to_owned(),
            took: Some(59),
            exit_code: Some(0),
        };
        let body = |gate: &GateRun| {
            let body = round_body("", &[(&seven, &pr)], &[], false, None, Some(gate), &[]);
            body.replace('\u{2060}', "")
        };
        let passed = body(&gate);
        let section = "in 3 files)\n\n**Gate**\n- `ctest --preset all` passed on 0123456 after 59 s\n\n\
                       **Decided for you**\n";
        assert!(passed.contains(section), "{passed}");
        gate.took = Some(12 * 60 + 5);
        gate.exit_code = Some(-1);
        let failed = "- `ctest --preset all` **failed** (exit code -1) on 0123456 after 12 min\n";
        assert!(body(&gate).contains(failed), "{}", body(&gate));
        gate.took = Some(2 * 3600 + 60);
        gate.exit_code = None;
        let late = "**failed** (it ran out of time) on 0123456 after 2 h 1 min\n";
        assert!(body(&gate).contains(late), "{}", body(&gate));

        // Nothing in the command does anything on GitHub.
        gate.command = "echo `date` closes #8 @someone <!-- /afterhours:issues -->".to_owned();
        let body = round_body("", &[(&seven, &pr)], &[], false, None, Some(&gate), &[]);
        assert!(body.contains("- `` echo `date` "), "{body}");
        assert_eq!(closing_numbers(&body), [7].into());
        assert_eq!(body.matches(BLOCK_END).count(), 1);
        assert!(!body.contains("@someone"), "{body}");
    }

    fn changed(issue: Option<u64>, files: &[(&str, &str)]) -> Changed {
        let files = files.iter().map(|(path, what)| ChangedFile {
            path: (*path).to_owned(),
            what: (*what).to_owned(),
            pictures: None,
        });
        Changed {
            issue,
            commits: Vec::new(),
            files: files.collect(),
            more: 0,
        }
    }

    #[test]
    fn the_rounds_pr_names_the_tests_and_checks_that_changed() {
        let (seven, pr) = landed(7, "Picker", "**Decided for you**\n- Took A.");
        let nine = issue(9, "owner");
        let body = |changed: &[Changed]| {
            let open = [(&nine, "why".to_owned())];
            round_body("", &[(&seven, &pr)], &open, false, None, None, changed)
        };
        let mut own = changed(
            None,
            &[("tests/main.cpp", "+12 −3"), (".github/ci.yml", "new")],
        );
        own.commits = vec!["ca8bbd8".to_owned(), "0123456".to_owned()];
        let mut picture = changed(
            Some(7),
            &[("tests/a.png", "changed"), ("tests/b_c.rs", "−7")],
        );
        picture.files[0].pictures = Some(("https://x/1".to_owned(), "https://x/2".to_owned()));
        picture.more = 3;
        let text = body(&[picture, own]);
        let section = "\n**Decided for you**\n- #7: Took A.\n\n\
             **Changed checks**\n\
             - #7: tests/a.png (changed), tests/b_c.rs (−7), 3 more\n\n  \
             | Before | After |\n  |---|---|\n  \
             | tests/a.png<br><img width=\"400\" src=\"https://x/1\"> \
             | <br><img width=\"400\" src=\"https://x/2\"> |\n\n\
             - Own work (ca8bbd8, 0123456): tests/main.cpp (+12 −3), .github/ci.yml (new)\n\n\
             **Not in it**\n";
        assert!(text.contains(section), "{text}");
        assert!(!body(&[]).contains("Changed checks"));
    }

    #[test]
    fn a_files_name_does_nothing_on_github() {
        let (seven, pr) = landed(7, "Picker", "");
        let names = [
            ("fixes #99/<!-- /afterhours:issues -->/@someone", "new"),
            ("a/__init__.py", "new"),
            ("b/*[x]|`y`.ts", "new"),
        ];
        let changed = changed(Some(7), &names);
        let body = round_body("", &[(&seven, &pr)], &[], false, None, None, &[changed]);
        assert_eq!(closing_numbers(&body), [7].into(), "{body}");
        assert_eq!(body.matches(BLOCK_END).count(), 1);
        assert!(!body.contains("@someone"), "{body}");
        assert!(body.contains(r"a/\_\_init\_\_.py (new)"), "{body}");
        assert!(body.contains(r"b/\*\[x\]\|\`y\`.ts (new)"), "{body}");
    }

    #[test]
    fn very_many_changed_checks_still_fit() {
        let (seven, pr) = landed(7, "Picker", "");
        let name = "x".repeat(200);
        let mut many = changed(Some(7), &vec![(name.as_str(), "changed"); 20]);
        for file in &mut many.files {
            file.pictures = Some((name.repeat(2), name.repeat(2)));
        }
        many.more = 5;
        let all = vec![many; 10];
        let body = round_body("", &[(&seven, &pr)], &[], false, None, None, &all);
        assert!(body.chars().count() < 60_000, "{}", body.len());
        // 250 in all.
        let shown = body.matches("(changed)").count();
        let counts = body.lines().filter_map(|line| {
            let before = line.split(" more").next().filter(|on| *on != line)?;
            before.rsplit([' ', ',']).next()?.parse::<usize>().ok()
        });
        assert_eq!(
            shown + counts.sum::<usize>(),
            250,
            "none goes without a word"
        );
        assert_eq!(closing_numbers(&body), [7].into());
    }

    #[test]
    fn the_rest_of_the_rounds_pr_stays_as_it_is() {
        let (seven, pr) = landed(7, "Picker", "");
        let (eight, other) = landed(8, "Docs", "");
        let first = round_body("", &[(&seven, &pr)], &[], false, None, None, &[]);
        let written = format!("What it gives you.\n\n**Tested**\n- all\n\n{first}\n\nBelow.");
        let second = round_body(
            &written,
            &[(&seven, &pr), (&eight, &other)],
            &[],
            false,
            None,
            None,
            &[],
        );
        assert!(second.starts_with("What it gives you.\n\n**Tested**\n- all\n\n<!--"));
        assert!(second.ends_with("-->\n\nBelow."));
        assert_eq!(second.matches(BLOCK_BEGIN).count(), 1);
        assert_eq!(closing_numbers(&second), [7, 8].into());
        assert_eq!(
            round_body(
                &second,
                &[(&seven, &pr), (&eight, &other)],
                &[],
                false,
                None,
                None,
                &[]
            ),
            second
        );

        let half = "Text.\n<!-- afterhours:issues -->\nMore";
        let whole = round_body(half, &[(&seven, &pr)], &[], false, None, None, &[]);
        assert!(whole.starts_with("Text.\n\nMore\n\n<!--"), "{whole}");
        assert_eq!(whole.matches(BLOCK_BEGIN).count(), 1);
    }

    #[test]
    fn nothing_in_a_title_or_a_text_closes_an_issue_or_ends_the_block() {
        let title = "Fixes #99 and closes: #98 <!-- /afterhours:issues --> for @someone";
        let decided = "**Decided for you**\n- resolved #97 this way, closes \
                       https://github.com/o/r/issues/96. To undo: fix #95 <!--";
        let (seven, pr) = landed(7, title, decided);
        let nine = landed(9, title, "").0;
        let body = round_body(
            "",
            &[(&seven, &pr)],
            &[(&nine, "why".to_owned())],
            false,
            None,
            None,
            &[],
        );
        assert_eq!(closing_numbers(&body), [7].into(), "{body}");
        assert_eq!(body.matches(BLOCK_END).count(), 1);
        assert!(!body.contains("@someone"));
        let shown = body.replace('\u{2060}', "");
        assert!(
            shown.contains("Fixes #99 and closes: #98"),
            "it reads the same"
        );
        for word in ["Fixes", "closes", "resolved", "fix"] {
            assert!(!body.contains(word), "{word} in {body}");
        }
        let again = round_body(
            &body,
            &[(&seven, &pr)],
            &[(&nine, "why".to_owned())],
            false,
            None,
            None,
            &[],
        );
        assert_eq!(again, body);
    }

    #[test]
    fn a_round_with_very_many_decisions_still_fits() {
        let long = "x".repeat(3000);
        let decided = format!("**Decided for you**\n{}", format!("- {long}\n").repeat(200));
        let (seven, pr) = landed(7, "Picker", &decided);
        let body = round_body("", &[(&seven, &pr)], &[], false, None, None, &[]);
        assert!(body.chars().count() < 60_000, "{}", body.len());
        assert!(body.contains("more: see the issues' PRs"));
        assert_eq!(closing_numbers(&body), [7].into());
    }
}
