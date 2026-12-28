//! Where an issue's run begins and how it went: pure functions of what GitHub and the run log
//! say.

use std::collections::BTreeSet;

use super::prompts::{
    AGAIN_NOTE, ANSWERED_PROMPT, INTERRUPTED_PROMPT, REOPENED_NOTE, STOPPED_PROMPT, TALKED_NOTE,
    TALKED_PROMPT,
};
use crate::github::{Issue, PrState, PullRequest};
use crate::model::{Problem, Step};
use crate::picker::{self, Due, open_pr};
use crate::runner::ClaudeError;
use crate::state::{Entry, ItemKind, Kept};
use crate::store::{Outcome, StepRecord};
use crate::worktree::BranchState;
use crate::{tools, worktree};

/// Fix-ci sessions per issue before red CI ends it, and those of one own work before its gate does.
pub const MAX_FIX_CI: u32 = 3;

/// Where an issue's run begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Implement,
    Review,
    /// The last session on a round's PR.
    Finish,
    /// The project's gate command on a round's branch.
    Gate,
    Ci,
    /// Only the landing is left; the branch may have to be updated and CI to pass again.
    Land,
}

impl Stage {
    /// The step the run log and the window show for it.
    pub fn step(self) -> Step {
        match self {
            Self::Implement => Step::Implement,
            Self::Review => Step::Review,
            Self::Finish => Step::Finish,
            Self::Gate => Step::Gate,
            Self::Ci | Self::Land => Step::Ci,
        }
    }
}

impl From<Step> for Stage {
    fn from(step: Step) -> Self {
        match step {
            Step::Implement => Self::Implement,
            Step::Review => Self::Review,
            Step::Finish => Self::Finish,
            Step::Gate => Self::Gate,
            Step::Ci => Self::Ci,
        }
    }
}

/// An issue the worker takes, or a round's own work, and where its run begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub issue: Issue,
    /// What it is taken for.
    pub entry: Entry,
    /// It is the own work of the entry's round.
    pub own: bool,
    /// The owner asked for this very thing, so its entry may be off.
    pub asked: bool,
    pub branch: String,
    /// What the worktree starts from, when it has to be made.
    pub from: String,
    /// The branch the PR merges into; `None` when a PR is there already.
    pub base: Option<String>,
    pub begin: Stage,
    /// The run log's row of the unfinished step a restart goes on with, and its attempt.
    pub row: Option<(i64, u32)>,
    /// The session to go on with instead of starting a fresh one, and what to tell it: without
    /// a prompt what a fresh one gets, after a talk with the owner.
    pub session: Option<(String, Option<&'static str>)>,
    /// What a fresh implement session has to know about earlier work on the issue.
    pub note: Option<String>,
    /// The owner handed the PR back: its session begins with their comments.
    pub handed_back: bool,
    /// The driver assigns the issue itself, because no fresh implement session will.
    pub claim: bool,
}

/// How a session starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    Fresh(String),
    /// `fresh` starts a new session when `claude` no longer has this one.
    Resume {
        session_id: String,
        prompt: String,
        fresh: String,
    },
}

/// The job that takes a picked issue, which has no open PR. One that ran before keeps its
/// branch; its session goes on when the owner stopped it or it stopped with a question. A
/// branch whose PR merged is never used again, nor one of `gone`: what the owner threw away with
/// its round, and what is another issue's. No issue works on the `default` branch: a push from
/// there needs nobody's click.
///
/// A read has no closed PRs. But one whose run got as far as a PR and that has none now lost
/// it: the owner closed it.
pub fn start_job(
    issue: &Issue,
    entry: Entry,
    last: Option<&StepRecord>,
    default: &str,
    gone: &BTreeSet<String>,
    session_id: impl Fn(&StepRecord) -> Option<String>,
) -> Job {
    let merged = |branch: &String| {
        let mut prs = issue.pull_requests.iter();
        prs.any(|pr| pr.state == PrState::Merged && pr.head_branch == *branch)
    };
    let on_default = |step: &&StepRecord| {
        let branch = step.branch.as_ref();
        branch.is_some_and(|branch| same_folder(branch, default))
    };
    let last = last.filter(|last| !on_default(last));
    let used = last.and_then(|step| step.branch.clone());
    let reopened = used.as_ref().is_some_and(merged);
    let base = issue.target.clone();
    let branch = used.filter(|branch| !merged(branch)).unwrap_or_else(|| {
        let first = worktree::branch_name(issue);
        // An issue's own line may name a branch that is not for issues.
        let not_ours =
            first == base || same_folder(&first, default) || first.starts_with("milestone/");
        let first = match not_ours {
            true => format!("issue/{}", issue.number),
            false => first,
        };
        let later = (2..).map(|n| format!("{first}-{n}"));
        let mut names = std::iter::once(first.clone()).chain(later);
        let taken = |name: &String| gone.iter().any(|gone| same_folder(gone, name));
        let free = names.find(|name| !merged(name) && !taken(name));
        free.unwrap_or(first)
    });
    let last = last.filter(|_| !reopened);
    let closed = issue.pull_requests.is_empty()
        && last.is_some_and(|last| {
            last.step != Step::Implement || last.outcome == Some(Outcome::Done)
        });
    let session = last.and_then(|step| {
        if let Some(session_id) = &step.talked_to {
            // Any other session needs to hear that a new PR is its task now.
            let on = step.step == Step::Implement && !closed;
            return Some((session_id.clone(), on.then_some(TALKED_PROMPT)));
        }
        let prompt = match (step.step, step.outcome) {
            (Step::Implement, Some(Outcome::Stopped)) => ANSWERED_PROMPT,
            (Step::Implement, Some(Outcome::Killed) | None) => STOPPED_PROMPT,
            _ => return None,
        };
        Some((session_id(step)?, Some(prompt)))
    });
    let note = match last {
        _ if reopened => Some(REOPENED_NOTE.to_owned()),
        Some(_) if closed => Some(format!(
            "The owner closed the PR of an earlier run without merging it. Find it with \
             `gh pr list --state closed --head {branch}`. Read on the PR and the issue why, look \
             at what the branch already holds, and open a new PR."
        )),
        Some(_) => Some(AGAIN_NOTE.to_owned()),
        None => None,
    };
    Job {
        issue: issue.clone(),
        entry,
        own: false,
        asked: false,
        branch,
        from: format!("origin/{base}"),
        base: Some(base),
        begin: Stage::Implement,
        row: None,
        claim: session.is_some(),
        session,
        note,
        handed_back: false,
    }
}

/// Whether two branches would get the same folder for their worktree. Windows ignores the case,
/// in git's own files too.
pub fn same_folder(one: &str, other: &str) -> bool {
    let folder = |branch: &str| branch.replace('/', "-");
    folder(one).eq_ignore_ascii_case(&folder(other))
}

/// The job that goes on with an issue whose open PR the owner handed back, at `step`.
pub fn continue_job(
    issue: &Issue,
    entry: Entry,
    step: Step,
    last: Option<&StepRecord>,
    session_id: impl Fn(&StepRecord) -> Option<String>,
) -> Option<Job> {
    let talked = last.and_then(|last| last.talked_to.clone());
    let stopped = last
        .filter(|last| last.step == step && matches!(last.outcome, Some(Outcome::Killed) | None))
        .and_then(session_id)
        .map(|session_id| (session_id, Some(STOPPED_PROMPT)));
    let session = talked.map(|session_id| (session_id, None)).or(stopped);
    Some(Job {
        session,
        handed_back: true,
        claim: true,
        ..pr_job(issue, entry, open_pr(issue)?, step.into())
    })
}

/// The job that brings an issue's PR to its landing. `asked`: the owner said so.
pub fn land_job(issue: &Issue, entry: Entry, pr: &PullRequest, asked: bool) -> Job {
    Job {
        asked,
        claim: issue.assignees.is_empty(),
        ..pr_job(issue, entry, pr, Stage::Land)
    }
}

/// Where a round's own work begins. `past_gate`: nothing is left for the gate on the PR's head.
pub fn own_begin(due: Due, past_gate: bool) -> Stage {
    match due {
        Due::Finish => Stage::Finish,
        Due::Ci if past_gate => Stage::Ci,
        Due::Ci => Stage::Gate,
    }
}

/// The job for a round's own work on `pr`, whose steps are `log`, the oldest first. `issue` is
/// that work as an issue. After the owner asked for changes (`handed_back`) the session that
/// knows the milestone goes on.
pub fn own_job(
    issue: &Issue,
    entry: Entry,
    pr: &PullRequest,
    begin: Stage,
    log: &[StepRecord],
    handed_back: bool,
    session_id: impl Fn(&StepRecord) -> Option<String>,
) -> Job {
    let talked = log.last().and_then(|last| last.talked_to.clone());
    // Not a fix-ci session, which knows only one failure, and not one that broke.
    let known = || {
        let mut steps = log.iter().rev().filter(|step| step.step == Step::Finish);
        steps
            .next()
            .filter(|step| step.outcome != Some(Outcome::Failed))
            .and_then(&session_id)
    };
    let session = match handed_back {
        true => talked.or_else(known).map(|session_id| (session_id, None)),
        false => None,
    };
    Job {
        own: true,
        session,
        handed_back,
        ..pr_job(issue, entry, pr, begin)
    }
}

/// The job that begins with the work on a PR that is there.
pub fn pr_job(issue: &Issue, entry: Entry, pr: &PullRequest, begin: Stage) -> Job {
    Job {
        issue: issue.clone(),
        entry,
        own: false,
        asked: false,
        branch: pr.head_branch.clone(),
        from: format!("origin/{}", pr.head_branch),
        base: None,
        begin,
        row: None,
        session: None,
        note: None,
        handed_back: false,
        claim: false,
    }
}

/// The job of the issue a restart interrupted at `step`. Its session goes on if one had begun.
pub fn resume_job(
    issue: &Issue,
    entry: Entry,
    own: bool,
    step: &StepRecord,
    session: Option<String>,
) -> Job {
    let interrupted = step.outcome.is_none();
    let begin = match step.step {
        step if interrupted => step.into(),
        Step::Implement => Stage::Review,
        Step::Review | Step::Ci | Step::Finish | Step::Gate => Stage::Ci,
    };
    let branch = step.branch.clone();
    let branch = branch.unwrap_or_else(|| worktree::branch_name(issue));
    let base =
        (begin == Stage::Implement && open_pr(issue).is_none()).then(|| issue.target.clone());
    Job {
        from: format!("origin/{}", base.as_deref().unwrap_or(&branch)),
        branch,
        issue: issue.clone(),
        entry,
        own,
        asked: false,
        base,
        begin,
        session: session
            .filter(|_| interrupted)
            .map(|session_id| (session_id, Some(INTERRUPTED_PROMPT))),
        note: None,
        handed_back: false,
        // An implement session claims the issue itself, and nobody claims a round's PR.
        claim: !own && issue.assignees.is_empty() && begin != Stage::Implement,
        row: interrupted.then_some((step.id, step.attempt)),
    }
}

/// How the job's first session begins: the one it goes on with, else a `fresh` one.
pub fn start_of(job: &Job, fresh: String) -> Start {
    match &job.session {
        Some((session_id, prompt)) => Start::Resume {
            session_id: session_id.clone(),
            prompt: match prompt {
                Some(prompt) => (*prompt).to_owned(),
                None if job.own => fresh.clone(),
                None => format!("{fresh}\n\n{TALKED_NOTE}"),
            },
            fresh,
        },
        None => Start::Fresh(fresh),
    }
}

/// Whether `step` came after `previous` in one run of the issue. A run's first step comes
/// after nothing, or after a run that ended.
pub fn follows(previous: &StepRecord, step: &StepRecord) -> bool {
    previous.outcome == Some(Outcome::Done)
        && match step.step {
            Step::Implement | Step::Finish => false,
            Step::Review => previous.step == Step::Implement,
            Step::Ci | Step::Gate => true,
        }
}

/// The step a restart goes on from, for an issue that ran when afterhours ended: its `newest`
/// one in the run log, unless the issue had ended. It is unfinished, or it was done and the
/// next step had not started. While the project is paused, it waits until that goes on. With
/// nothing on, it is a landing the owner asked for.
pub fn to_resume(kept: &Kept, own: bool, newest: Option<StepRecord>) -> Option<StepRecord> {
    let step = newest?;
    let ended = kept.items.iter().any(|item| {
        item.issue == step.issue
            && matches!(
                item.kind,
                ItemKind::Question | ItemKind::Stopped | ItemKind::Failed | ItemKind::Look
            )
    });
    let goes_on = match step.outcome {
        None => true,
        // Green CI ends an issue; a CI step with a session pushed a fix, and CI runs again. A
        // round's own work has to note what passed.
        Some(Outcome::Done) => own || step.step != Step::Ci || step.session_id.is_some(),
        Some(_) => false,
    };
    (!ended && goes_on).then_some(step)
}

/// The implement step's outcome as GitHub shows it after the session: an open PR that
/// closes the issue means done; the issue unassigned with more comments than
/// `comments_before`, or with `needs-design`, means stopped; neither means failed.
pub fn implement_outcome(comments_before: u32, after: &Issue) -> Outcome {
    if open_pr(after).is_some() {
        Outcome::Done
    } else if after.assignees.is_empty()
        && (after.comment_count > comments_before || after.has_label(picker::NEEDS_DESIGN))
    {
        Outcome::Stopped
    } else {
        Outcome::Failed
    }
}

/// Whether the driver itself opens the PR of an implement session that ended without one: only
/// when nothing but the PR is missing, as far as it can tell. The session ended by itself (it was
/// not `cut`), all its work is committed on the job's branch, and its prompt named a base.
pub fn lacks_only_its_pr(job: &Job, default: &str, cut: bool, work: &BranchState) -> bool {
    let ours = !same_folder(&job.branch, default) && !job.branch.starts_with("milestone/");
    let whole = work.ahead > 0 && !work.dirty && work.stray.is_none();
    job.base.is_some() && ours && !cut && whole
}

/// What the driver saw while it waited for CI on the PR's head commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiWait {
    Green {
        head: String,
    },
    Red {
        head: String,
    },
    /// No check reported within the grace. `round`: the PR merges into a round's branch.
    NoChecks {
        head: String,
        round: bool,
    },
    /// The PR conflicts with its base, so GitHub starts no checks.
    Conflict,
    /// After an update-branch, the PR's head did not move within the grace.
    Stale,
    Merged,
    Closed,
    Killed,
}

/// What follows a CI wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiNext {
    /// It passed on this head. Without `checks` there are none on such a PR.
    Passed {
        head: String,
        checks: bool,
    },
    Merged,
    Conflict,
    /// Start a fix-ci session; `head` is the commit whose checks failed.
    Fix {
        head: String,
    },
    Fail(String),
    Killed,
}

/// The CI rule: green (or no CI at all) passes; red starts a fix-ci session until
/// [`MAX_FIX_CI`] attempts were made, then fails. `waits` counts the CI waits of this round
/// so far, this one included.
pub fn ci_next(wait: CiWait, waits: u32) -> CiNext {
    match wait {
        CiWait::Green { head } => CiNext::Passed { head, checks: true },
        CiWait::NoChecks { head, .. } => CiNext::Passed {
            head,
            checks: false,
        },
        CiWait::Merged => CiNext::Merged,
        CiWait::Conflict => CiNext::Conflict,
        CiWait::Closed => CiNext::Fail("Its PR was closed".to_owned()),
        CiWait::Red { .. } if waits > MAX_FIX_CI => CiNext::Fail(format!(
            "Its checks are still red after {MAX_FIX_CI} tries to fix them"
        )),
        CiWait::Red { head } => CiNext::Fix { head },
        CiWait::Stale => CiNext::Fail("GitHub did not bring its branch up to date".to_owned()),
        CiWait::Killed => CiNext::Killed,
    }
}

/// Which CI wait of its round step `id` is, counted from the run log (`steps`, oldest
/// first): the CI steps right before it that ended done, each with its fix-ci session,
/// belong to the same round. So a restart gives no new fix-ci sessions, but an issue handed
/// back after its CI failed or was stopped gets a full round. The gate's steps between them count
/// for nothing.
pub fn ci_waits(steps: &[StepRecord], id: i64) -> u32 {
    let before = steps
        .iter()
        .rev()
        .skip_while(|step| step.id != id)
        .skip(1)
        .filter(|step| !(step.step == Step::Gate && step.outcome == Some(Outcome::Done)))
        .take_while(|step| {
            step.step == Step::Ci
                && step.outcome == Some(Outcome::Done)
                && step.session_id.is_some()
        })
        .count();
    u32::try_from(before).unwrap_or(u32::MAX - 1) + 1
}

/// How many sessions of one own work tried to fix the gate before its step `id`, counted from the
/// run log as [`ci_waits`] does. It began with a finish session, after CI passed, or with a step
/// that had failed: the owner's Continue gives that one new sessions.
pub fn gate_tries(steps: &[StepRecord], id: i64) -> u32 {
    let before = steps.iter().rev().skip_while(|step| step.id != id).skip(1);
    let own = before.take_while(|step| {
        let on = match step.step {
            Step::Gate => true,
            Step::Ci => step.session_id.is_some(),
            _ => false,
        };
        on && step.outcome == Some(Outcome::Done)
    });
    let tries = own.filter(|step| step.step == Step::Gate && step.session_id.is_some());
    u32::try_from(tries.count()).unwrap_or(u32::MAX)
}

/// How the messages of Claude Code begin that say that its sign-in does not work. Its error
/// reference has them: code.claude.com/docs/en/errors.
const SIGNED_OUT: [&str; 11] = [
    "not logged in",
    "login expired",
    "please run /login",
    "failed to authenticate",
    "invalid api key",
    "oauth token",
    "oauth session",
    "authentication required",
    "authentication_error",
    "could not resolve authentication method",
    "your account does not have access to claude",
];

/// The same for those that say that Claude did not answer, or not to the end.
const NO_ANSWER: [&str; 40] = [
    // The service.
    "internal server error",
    "repeated 529",
    "overloaded",
    "opus is experiencing high load",
    "sonnet is experiencing high load",
    "fable is experiencing high load",
    "server is temporarily limiting requests",
    "claude is temporarily limiting requests",
    "request rejected (429)",
    "server error",
    "api returned an empty or malformed response",
    // The time.
    "request timed out",
    "no response from api",
    "stream idle timeout",
    "your computer went to sleep",
    // The answer broke off.
    "connection lost",
    "connection closed",
    "connection dropped",
    "connection error",
    "the response stopped arriving",
    "the response stalled",
    "part of the response never arrived",
    "the response stream was malformed",
    "streaming response ended",
    "response stalled",
    "content block",
    "stream event unreadable",
    "socket is closed",
    // The way there.
    "unable to connect",
    "connection refused",
    "can't reach the api server",
    "no internet route",
    "couldn't connect through your proxy",
    "failed to connect",
    "connect econnrefused",
    "getaddrinfo",
    "fetch failed",
    "network error",
    // Another session renews the sign-in right now.
    "failed to refresh oauth token",
    "could not refresh your login",
];

/// How Claude Code says that auto mode's safety check is down: it ends the session after some
/// answers without one. It says so in a list of errors, and others may stand before it.
const NO_CHECK: &str = "the server returned no safety verdict for the last";

/// What keeps `claude` itself from working, when that is why a session ended with these words.
/// Never the issue's failure: the same session goes on once it is put right.
///
/// The category and the HTTP status decide. The words only do where they say nothing, and only
/// by how they begin: what a session worked on may speak of time-outs, too. [`NO_CHECK`] counts
/// anywhere, as nobody else says that.
pub fn claude_problem(said: &ClaudeError) -> Option<Problem> {
    let lower = said.text.trim().to_lowercase();
    let api = lower.strip_prefix("api error:").map(str::trim_start);
    let number = api.and_then(|text| text.split(' ').next()?.parse::<u16>().ok());
    let begins = |all: &[&str]| {
        let words = api.unwrap_or(&lower);
        all.iter().any(|text| words.starts_with(text))
    };
    match said.category.as_deref() {
        Some("authentication_failed") => Some(tools::claude_signed_out()),
        Some("oauth_org_not_allowed" | "account_on_hold" | "billing_error") => {
            Some(tools::claude_refuses_the_account())
        }
        Some("server_error" | "overloaded" | "rate_limit") => Some(tools::claude_offline()),
        None | Some("unknown") => match said.status.or(number) {
            Some(401) => Some(tools::claude_signed_out()),
            Some(429 | 500..) => Some(tools::claude_offline()),
            _ if begins(&SIGNED_OUT) => Some(tools::claude_signed_out()),
            _ if begins(&NO_ANSWER) || lower.contains(NO_CHECK) => Some(tools::claude_offline()),
            _ => None,
        },
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::fake::{green_pr, issue};
    use crate::model::ProblemKind;
    use crate::state::{Item, RunState};

    const ROUND: &str = "milestone/m1";

    fn m1() -> Entry {
        Entry::Milestone("M1".to_owned())
    }

    fn record(id: i64, step: Step, outcome: Option<Outcome>) -> StepRecord {
        StepRecord {
            id,
            issue: 1,
            step,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: Some("feat/recorded".to_owned()),
            started_at: 1,
            ended_at: None,
            outcome,
            talked_to: None,
            gate: None,
        }
    }

    fn with_session(step: StepRecord, session: &str) -> StepRecord {
        StepRecord {
            session_id: Some(session.to_owned()),
            ..step
        }
    }

    fn own(step: &StepRecord) -> Option<String> {
        step.session_id.clone()
    }

    fn picked(issue: &Issue, last: Option<&StepRecord>, gone: &[&str]) -> Job {
        let gone = gone.iter().map(|&branch| branch.to_owned()).collect();
        start_job(issue, m1(), last, "main", &gone, own)
    }

    #[test]
    fn a_ci_round_counts_only_its_own_fix_ci_sessions() {
        let fixed = |id| StepRecord {
            session_id: Some("s".to_owned()),
            ..record(id, Step::Ci, Some(Outcome::Done))
        };
        let waiting = |id| record(id, Step::Ci, None);
        let failed = record(3, Step::Ci, Some(Outcome::Failed));
        let green = record(3, Step::Ci, Some(Outcome::Done));
        for (steps, waits) in [
            (vec![waiting(1)], 1),
            (vec![fixed(1), fixed(2), waiting(4)], 3),
            // Handed back after a failure, or updated after green CI: a new round.
            (vec![fixed(1), fixed(2), failed, waiting(4)], 1),
            (vec![fixed(1), fixed(2), green, waiting(4)], 1),
            (
                vec![
                    fixed(1),
                    record(2, Step::Review, Some(Outcome::Done)),
                    waiting(4),
                ],
                1,
            ),
        ] {
            assert_eq!(ci_waits(&steps, steps.last().unwrap().id), waits);
        }
    }

    #[test]
    fn a_restart_goes_on_only_with_an_issue_that_had_not_ended() {
        let running = Kept {
            run_state: RunState::Running,
            ..Kept::default()
        };
        let done = Some(Outcome::Done);
        for (step, outcome, goes_on) in [
            (Step::Review, None, true),
            (Step::Implement, done, true),
            (Step::Review, done, true),
            (Step::Ci, done, false),
            (Step::Implement, Some(Outcome::Stopped), false),
            (Step::Ci, Some(Outcome::Failed), false),
        ] {
            let step = record(1, step, outcome);
            let resumed = to_resume(&running, false, Some(step.clone()));
            assert_eq!(resumed.is_some(), goes_on, "{step:?}");
        }
        let fix_pushed = with_session(record(1, Step::Ci, done), "s");
        assert!(to_resume(&running, false, Some(fix_pushed)).is_some());
        // CI was green, but the round does not know yet which commit passed.
        let green = record(1, Step::Ci, done);
        assert!(to_resume(&running, true, Some(green)).is_some());

        let ended = |kind| Kept {
            items: vec![Item {
                issue: 1,
                title: String::new(),
                kind,
                reason: String::new(),
                question: None,
                since: 1,
            }],
            ..running.clone()
        };
        let review = record(1, Step::Review, None);
        for kind in [
            ItemKind::Stopped,
            ItemKind::Failed,
            ItemKind::Question,
            ItemKind::Look,
        ] {
            assert_eq!(to_resume(&ended(kind), false, Some(review.clone())), None);
        }
        // What was kept of an earlier PR's worktree says nothing about this run.
        let kept = ended(ItemKind::WorktreeKept);
        assert!(to_resume(&kept, false, Some(review.clone())).is_some());
        // Paused before the last restart had gone on with it: Resume does. With nothing on, the
        // owner let its PR land.
        for run_state in [RunState::Pausing, RunState::Paused, RunState::Idle] {
            let kept = Kept {
                run_state,
                ..Kept::default()
            };
            assert!(to_resume(&kept, false, Some(review.clone())).is_some());
        }
        // The owner let one land while its milestone was off.
        assert!(to_resume(&Kept::default(), false, Some(review.clone())).is_some());
        assert_eq!(to_resume(&running, false, None), None);
    }

    #[test]
    fn a_picked_issue_goes_on_with_its_session_unless_it_failed_or_its_pr_was_closed() {
        let plain = issue(1, "owner");
        let start = |step, outcome| {
            let last = with_session(record(1, step, Some(outcome)), "s1");
            picked(&plain, Some(&last), &[])
        };

        let stopped = start(Step::Implement, Outcome::Killed);
        let session = |prompt| Some(("s1".to_owned(), Some(prompt)));
        assert_eq!(stopped.session, session(STOPPED_PROMPT));
        assert_eq!(stopped.branch, "feat/recorded");
        assert!(stopped.claim, "no fresh session claims it");
        let answered = start(Step::Implement, Outcome::Stopped);
        assert_eq!(answered.session, session(ANSWERED_PROMPT));

        let failed = start(Step::Implement, Outcome::Failed);
        assert_eq!(failed.session, None);
        assert!(failed.note.unwrap().contains("did not finish"));
        // It had a PR, and has none now.
        for (step, outcome) in [
            (Step::Implement, Outcome::Done),
            (Step::Review, Outcome::Killed),
            (Step::Ci, Outcome::Failed),
        ] {
            let closed = start(step, outcome);
            assert_eq!(closed.session, None);
            let note = closed.note.unwrap();
            assert!(note.contains("The owner closed the PR"), "{note}");
            assert!(note.contains("--head feat/recorded`"), "{note}");
        }

        let new = picked(&plain, None, &[]);
        assert_eq!((new.session, new.note, new.claim), (None, None, false));
        assert_eq!(new.branch, "issue/1-issue-1");
        assert_eq!(new.from, "origin/main");
        assert_eq!(new.base.as_deref(), Some("main"));
    }

    #[test]
    fn a_failed_issue_goes_on_in_the_session_the_owner_talked_to() {
        let mut last = with_session(record(1, Step::Implement, Some(Outcome::Failed)), "s1");
        let resumes = |last: &StepRecord| picked(&issue(1, "owner"), Some(last), &[]).session;
        assert_eq!(resumes(&last), None, "a failed session starts again");
        last.talked_to = Some("s1".to_owned());
        assert_eq!(resumes(&last), Some(("s1".to_owned(), Some(TALKED_PROMPT))));
        // A review session learns that it has to open a new PR.
        last.step = Step::Review;
        assert_eq!(resumes(&last), Some(("s1".to_owned(), None)));
    }

    #[test]
    fn an_issue_of_a_round_starts_from_the_rounds_branch() {
        let mut issue = issue(1, "owner");
        issue.target = ROUND.to_owned();
        let job = picked(&issue, None, &[]);
        assert_eq!(job.from, format!("origin/{ROUND}"));
        assert_eq!(job.base.as_deref(), Some(ROUND));
    }

    #[test]
    fn a_branch_whose_pr_merged_or_that_was_thrown_away_is_never_used_again() {
        let mut again = issue(1, "owner");
        let merged = |branch: &str| PullRequest {
            head_branch: branch.to_owned(),
            state: PrState::Merged,
            ..green_pr(9)
        };
        again.pull_requests = vec![merged("feat/recorded")];
        let last = with_session(record(1, Step::Ci, Some(Outcome::Done)), "s1");
        let reopened = picked(&again, Some(&last), &[]);
        assert_eq!(reopened.branch, "issue/1-issue-1");
        assert_eq!(reopened.session, None);
        assert_eq!(reopened.note.as_deref(), Some(REOPENED_NOTE));
        again.pull_requests.push(merged("issue/1-issue-1"));
        let third = picked(&again, Some(&last), &["issue/1-issue-1-2"]);
        assert_eq!(third.branch, "issue/1-issue-1-3");
    }

    #[test]
    fn a_line_in_an_issue_never_makes_it_work_on_a_rounds_branch() {
        let mut named = issue(1, "owner");
        named.body = "Branch `milestone/m2` · size S".to_owned();
        assert_eq!(picked(&named, None, &[]).branch, "issue/1");
    }

    #[test]
    fn no_issue_works_on_the_default_branch() {
        let mut named = issue(1, "owner");
        named.target = ROUND.to_owned();
        for line in ["main", "Main"] {
            named.body = format!("Branch `{line}` · size S");
            assert_eq!(picked(&named, None, &[]).branch, "issue/1", "{line}");
        }
        // Nor one that did before afterhours looked at that.
        let mut last = with_session(record(1, Step::Implement, Some(Outcome::Stopped)), "s1");
        last.branch = Some("main".to_owned());
        let again = picked(&named, Some(&last), &[]);
        assert_eq!(again.branch, "issue/1");
        assert_eq!(again.session, None, "it knows another folder");
    }

    #[test]
    fn a_branch_of_another_issue_is_never_used_except_by_one_that_ran_there() {
        let mut named = issue(2, "owner");
        named.body = "Branch `feat/parser` · size S".to_owned();
        assert_eq!(picked(&named, None, &[]).branch, "feat/parser");
        assert_eq!(
            picked(&named, None, &["feat/parser"]).branch,
            "feat/parser-2"
        );
        // Another name, but the same folder.
        for other in ["feat-parser", "Feat/Parser"] {
            assert_eq!(picked(&named, None, &[other]).branch, "feat/parser-2");
        }
        let last = record(1, Step::Implement, Some(Outcome::Failed));
        let again = picked(&named, Some(&last), &["feat/recorded"]);
        assert_eq!(again.branch, "feat/recorded");
    }

    #[test]
    fn the_own_work_goes_on_in_the_session_that_knows_the_milestone() {
        let pr = green_pr(50);
        let work = issue(50, "owner");
        let job =
            |log: &[StepRecord], begin, back| own_job(&work, m1(), &pr, begin, log, back, own);
        let done = Some(Outcome::Done);
        let finish = with_session(record(1, Step::Finish, done), "s-finish");
        let fix = with_session(record(2, Step::Ci, done), "s-fix");
        let log = [finish.clone(), fix];
        let first = job(&log, Stage::Finish, false);
        assert_eq!((first.session.clone(), first.begin), (None, Stage::Finish));
        assert!(first.own && !first.claim);
        let back = job(&log, Stage::Finish, true);
        assert_eq!(back.session, Some(("s-finish".to_owned(), None)));
        // One that broke starts again, and a talk comes before all.
        let mut broken = StepRecord {
            outcome: Some(Outcome::Failed),
            ..finish
        };
        assert_eq!(job(&[broken.clone()], Stage::Finish, true).session, None);
        broken.talked_to = Some("s-talk".to_owned());
        let talked = job(&[broken], Stage::Finish, true);
        assert_eq!(talked.session, Some(("s-talk".to_owned(), None)));
        // The gate comes before CI, unless it passed there.
        assert_eq!(own_begin(Due::Finish, false), Stage::Finish);
        assert_eq!(own_begin(Due::Ci, true), Stage::Ci);
        assert_eq!(own_begin(Due::Ci, false), Stage::Gate);
    }

    #[test]
    fn the_gate_and_the_checks_count_their_sessions_apart() {
        let done = Some(Outcome::Done);
        let fixed = |id, step| with_session(record(id, step, done), "s");
        let passed = |id, step| record(id, step, done);
        let mut steps = vec![
            // An own work before this one, which got through.
            fixed(1, Step::Gate),
            passed(2, Step::Gate),
            passed(3, Step::Ci),
            // This one begins with the gate: the driver only brought the branch up to date.
            fixed(4, Step::Gate),
            passed(5, Step::Gate),
            fixed(6, Step::Ci),
            fixed(7, Step::Gate),
            passed(8, Step::Gate),
        ];
        steps.push(record(9, Step::Ci, None));
        assert_eq!(ci_waits(&steps, 9), 2);
        steps[8] = record(9, Step::Gate, None);
        assert_eq!(gate_tries(&steps, 9), 2);
        // A finish session begins a new one, and so does what the owner handed back.
        steps[3] = fixed(4, Step::Finish);
        assert_eq!(gate_tries(&steps, 9), 1);
        steps[6].outcome = Some(Outcome::Failed);
        assert_eq!(gate_tries(&steps, 9), 0);
    }

    #[test]
    fn a_restart_begins_where_the_run_was() {
        let mut with_pr = issue(1, "owner");
        with_pr.pull_requests = vec![green_pr(9)];
        let job = |own, step: &StepRecord, session: Option<&str>| {
            resume_job(&with_pr, m1(), own, step, session.map(str::to_owned))
        };
        let review = record(3, Step::Review, None);
        let resumed = job(false, &review, Some("s1"));
        assert_eq!(resumed.begin, Stage::Review);
        assert_eq!(resumed.row, Some((3, 1)), "the same row");
        let session = Some(("s1".to_owned(), Some(INTERRUPTED_PROMPT)));
        assert_eq!(resumed.session, session);
        assert!(resumed.claim, "nobody has it");
        let done = Some(Outcome::Done);
        for (step, next) in [
            (Step::Implement, Stage::Review),
            (Step::Review, Stage::Ci),
            (Step::Finish, Stage::Ci),
            (Step::Ci, Stage::Ci),
        ] {
            let own = step == Step::Finish;
            let resumed = job(own, &record(3, step, done), Some("s1"));
            assert_eq!(resumed.begin, next, "after {step:?}");
            assert_eq!((resumed.row, resumed.session), (None, None));
            assert_eq!(resumed.claim, !own);
        }
    }

    #[test]
    fn the_driver_opens_a_pr_only_when_nothing_else_is_missing() {
        let job = picked(&issue(1, "owner"), None, &[]);
        let whole = BranchState {
            ahead: 1,
            dirty: false,
            stray: None,
        };
        let opens = |job: &Job, cut, work: &BranchState| lacks_only_its_pr(job, "main", cut, work);
        assert!(opens(&job, false, &whole));
        assert!(!opens(&job, true, &whole), "it did not end by itself");
        let nothing = BranchState {
            ahead: 0,
            ..whole.clone()
        };
        let dirty = BranchState {
            dirty: true,
            ..whole.clone()
        };
        let stray = BranchState {
            stray: Some("A submodule has more".to_owned()),
            ..whole.clone()
        };
        for work in [nothing, dirty, stray] {
            assert!(!opens(&job, false, &work), "{work:?}");
        }
        // Its prompt named no base, because it had a PR, which somebody closed since.
        let had_one = Job {
            base: None,
            ..job.clone()
        };
        assert!(!opens(&had_one, false, &whole));
        for branch in ["main", "Main", ROUND] {
            let not_its_own = Job {
                branch: branch.to_owned(),
                ..job.clone()
            };
            assert!(!opens(&not_its_own, false, &whole), "{branch}");
        }
    }

    #[test]
    fn implement_outcomes_come_from_github() {
        let mut done = issue(1, "owner");
        done.assignees = vec!["owner".to_owned()];
        done.pull_requests = vec![green_pr(9)];
        assert_eq!(implement_outcome(0, &done), Outcome::Done);

        let mut stopped = issue(1, "owner");
        stopped.comment_count = 3;
        assert_eq!(implement_outcome(2, &stopped), Outcome::Stopped);
        // The label says so too, for a question that went into an earlier comment.
        let mut labelled = stopped.clone();
        labelled.labels = vec![picker::NEEDS_DESIGN.to_owned()];
        assert_eq!(implement_outcome(3, &labelled), Outcome::Stopped);

        // No new comment, or still assigned, or only a merged PR: failed.
        assert_eq!(implement_outcome(3, &stopped), Outcome::Failed);
        let mut assigned = stopped.clone();
        assigned.assignees = vec!["owner".to_owned()];
        assert_eq!(implement_outcome(2, &assigned), Outcome::Failed);
        let mut merged = issue(1, "owner");
        merged.pull_requests = vec![PullRequest {
            state: PrState::Merged,
            ..green_pr(9)
        }];
        assert_eq!(implement_outcome(0, &merged), Outcome::Failed);
    }

    #[test]
    fn an_update_branch_that_moves_nothing_fails() {
        assert!(matches!(ci_next(CiWait::Stale, 1), CiNext::Fail(_)));
    }

    #[test]
    fn red_ci_gets_three_fix_attempts() {
        let head = || "h".to_owned();
        let red = || CiWait::Red { head: head() };
        for attempt in 1..=MAX_FIX_CI {
            assert_eq!(ci_next(red(), attempt), CiNext::Fix { head: head() });
        }
        assert!(matches!(ci_next(red(), MAX_FIX_CI + 1), CiNext::Fail(_)));
        let passed = |checks| CiNext::Passed {
            head: head(),
            checks,
        };
        let none = CiWait::NoChecks {
            head: head(),
            round: true,
        };
        assert_eq!(ci_next(CiWait::Green { head: head() }, 9), passed(true));
        assert_eq!(ci_next(none, 9), passed(false));
        assert_eq!(ci_next(CiWait::Merged, 9), CiNext::Merged);
        assert_eq!(ci_next(CiWait::Conflict, 9), CiNext::Conflict);
        assert!(matches!(ci_next(CiWait::Closed, 1), CiNext::Fail(_)));
        assert_eq!(ci_next(CiWait::Killed, 1), CiNext::Killed);
    }

    fn said(text: &str, category: Option<&str>, status: Option<u16>) -> ClaudeError {
        ClaudeError {
            text: text.to_owned(),
            category: category.map(str::to_owned),
            status,
        }
    }

    /// The texts are those of Claude Code's error reference and of older versions.
    #[test]
    fn what_claude_code_says_when_it_cannot_work() {
        let kind = |text: &str| claude_problem(&said(text, None, None)).map(|it| it.kind);
        for signed_out in [
            "Not logged in · Please run /login",
            "Invalid API key · Please run /login",
            "Login expired · Please run /login",
            "OAuth token revoked · Please run /login",
            "OAuth token has expired",
            "Please run /login · API Error: 401 OAuth access token has expired",
            "Failed to authenticate: OAuth session expired and could not be refreshed",
            "Failed to authenticate. API Error: 401 Invalid authentication credentials",
            "API Error: 401 {\"type\":\"authentication_error\"}",
        ] {
            assert_eq!(
                kind(signed_out),
                Some(ProblemKind::ClaudeSignedOut),
                "{signed_out}"
            );
        }
        for away in [
            // The service has trouble.
            "API Error: 500 Internal server error. This is a server-side issue, usually temporary",
            "API Error: 500 {\"type\":\"error\",\"error\":{\"type\":\"api_error\"}}",
            "API Error: 502 Bad Gateway",
            "API Error: 529 {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"}}",
            "API Error: Repeated 529 Overloaded errors. The API is at capacity",
            "Opus is experiencing high load, please use /model to switch to Sonnet",
            "API Error: Server is temporarily limiting requests (not your usage limit)",
            "API Error: Request rejected (429) · this may be a temporary capacity issue.",
            "API returned an empty or malformed response (HTTP 200) — check for a proxy",
            // It takes too long, or breaks off.
            "Request timed out",
            "API Error: Request timed out.",
            "Request timed out. Check your internet connection and proxy settings",
            "API Error: No response from API (waited 180s)",
            "API Error: Stream idle timeout - no chunks received",
            "API Error: Server error mid-response. The response above may be incomplete.",
            "API Error: Connection lost mid-response. The response above may be incomplete.",
            "API Error: Connection closed mid-response. The response above may be incomplete.",
            "API Error: Response stalled mid-stream. The response above may be incomplete.",
            "API Error: The response stopped arriving. The response above may be incomplete.",
            "Connection lost before a response was produced",
            "The response stalled before a response was produced",
            // The PC slept.
            "Your computer went to sleep mid-response",
            "Your computer went to sleep before a response was produced",
            // The way there is blocked.
            "Unable to connect to API. Check your internet connection",
            "Unable to connect to API (ECONNRESET)",
            "Connection refused — a firewall or proxy may be blocking it (ConnectionRefused)",
            "Can't reach the API server — check your internet or DNS (FailedToOpenSocket)",
            "No internet route — check your connection or VPN (EHOSTUNREACH)",
            "Couldn't connect through your proxy (ERR_PROXY_TUNNEL)",
            "Connection dropped (ECONNRESET)",
            "Socket is closed",
            "API Error: Connection error.",
            "getaddrinfo ENOTFOUND api.anthropic.com",
            // Two sessions renew the sign-in at once.
            "Failed to refresh OAuth token: another Claude Code process is refreshing it",
            // Nobody checks whether what the session wants to do is safe.
            "Auto mode is unavailable — the server returned no safety verdict for the last 10 \
             responses, so Claude stopped. Send a message to try again, or switch out of auto mode.",
            "[ede_diagnostic] result_type=user; Auto mode is unavailable — the server returned no \
             safety verdict for the last 10 responses, so Claude stopped.",
        ] {
            assert_eq!(kind(away), Some(ProblemKind::Offline), "{away}");
        }
        for failure in [
            "",
            "Prompt is too long",
            "API Error: 400 messages.1: tool_use ids were found without tool_result blocks",
            "The model's tool call could not be parsed (retry also failed).",
            "No conversation found with session ID: 1",
            // Not how one of Claude Code's own messages begins.
            "The tests failed: connection refused, request timed out",
            "The new test says: API Error: 500 Internal server error",
        ] {
            assert_eq!(kind(failure), None, "{failure}");
        }
    }

    #[test]
    fn the_category_and_the_status_decide_before_the_words() {
        let kind = |category, status| {
            let said = said("Something new went wrong", category, status);
            claude_problem(&said).map(|it| it.kind)
        };
        for away in ["server_error", "overloaded", "rate_limit"] {
            assert_eq!(kind(Some(away), None), Some(ProblemKind::Offline), "{away}");
        }
        for account in [
            "authentication_failed",
            "oauth_org_not_allowed",
            "account_on_hold",
            "billing_error",
        ] {
            let signed_out = Some(ProblemKind::ClaudeSignedOut);
            assert_eq!(kind(Some(account), None), signed_out, "{account}");
        }
        for status in [429, 500, 503, 529] {
            for category in [None, Some("unknown")] {
                assert_eq!(kind(category, Some(status)), Some(ProblemKind::Offline));
            }
        }
        assert_eq!(kind(None, Some(401)), Some(ProblemKind::ClaudeSignedOut));
        assert_eq!(kind(None, Some(400)), None);
        // What is wrong with the request itself does not pass by itself.
        for own in ["invalid_request", "max_output_tokens", "model_not_found"] {
            let said = said("Request timed out", Some(own), None);
            assert_eq!(claude_problem(&said), None, "{own}");
        }
    }
}
