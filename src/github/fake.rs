//! An in-memory [`Github`] for tests.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};

use super::*;

/// A repository `o/r` with the default branch `main` that works like GitHub where the driver
/// depends on it:
///
/// - A snapshot shows open issues, open and merged PRs and the asked branches, nothing else.
/// - A PR's text says which issues it closes. GitHub's own link ([`PullRequest::closes`]) is
///   there only for one that merges into the default branch.
/// - A merge into the default branch closes these issues, and deletes the PR's branch after
///   [`FakeGithub::delete_merged_branches`]. One into another branch closes nothing. Either
///   leaves the other PRs and branches behind.
/// - A new commit on a branch is the new head of its open PR, with pending CI unless it has no
///   checks. So is an update of the PR's branch, which also makes the merge state clean.
/// - Deleting a branch closes the open PRs from it and into it. When it goes with its PR's
///   merge, those into it merge where that one did.
///
/// Issues come with their PRs in [`Issue::pull_requests`], as [`link_prs`] would give them:
/// [`FakeGithub::set`] and [`FakeGithub::edit`] take the PRs out and write `Closes #n` into
/// their texts. Every PR and branch write and every comment goes into [`FakeGithub::writes`].
#[derive(Default)]
pub struct FakeGithub {
    state: Mutex<State>,
    labels_added: Mutex<Vec<(u64, String)>>,
    repo_labels: Mutex<Vec<String>>,
    labels_created: Mutex<Vec<NewLabel>>,
    writes: Mutex<Vec<Write>>,
    merge_error: Mutex<Option<String>>,
    branch_merge_error: Mutex<Option<String>>,
    /// How many retargets still fail.
    failing_retargets: Mutex<u32>,
    /// The branches whose merges conflict, `(into, from)`.
    conflicts: Mutex<BTreeSet<(String, String)>>,
    /// How long a snapshot takes.
    read_delay: Mutex<Duration>,
    reads: Mutex<u32>,
    /// The branches that snapshots were asked for.
    asked: Mutex<BTreeSet<String>>,
    /// Nothing gets through to GitHub.
    offline: Mutex<bool>,
    /// See [`FakeGithub::lose_connection`].
    breaks: Mutex<bool>,
    /// Issues the driver assigned, in order.
    assigned: Mutex<Vec<u64>>,
    /// Comments that were there or that sessions wrote, by issue or PR.
    others: Mutex<Vec<(u64, CommentText)>>,
    unassign_error: Mutex<Option<String>>,
    /// See [`FakeGithub::allow_methods`].
    methods: Mutex<BTreeMap<String, Option<Vec<MergeMethod>>>>,
    /// See [`FakeGithub::move_at_the_merge`].
    moves: Mutex<Option<String>>,
    /// See [`FakeGithub::merges_meanwhile`].
    meanwhile: Mutex<Option<u64>>,
    /// See [`FakeGithub::update_late`].
    late: Mutex<u32>,
}

struct State {
    repo: Repo,
    /// The open milestones, by title, with their numbers.
    milestones: BTreeMap<String, u64>,
    /// The descriptions of those that have one, by title.
    descriptions: BTreeMap<String, String>,
    /// All issues, closed ones too, without their PRs.
    issues: BTreeMap<u64, Issue>,
    /// All PRs, closed ones too. Their texts say whose they are.
    prs: BTreeMap<u64, PullRequest>,
    branches: BTreeMap<String, Branch>,
    delete_merged_branches: bool,
    /// See [`FakeGithub::run_checks`].
    checks: Option<CiStatus>,
    /// What the commits that came since the start were made from.
    parents: BTreeMap<String, Vec<String>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            repo: repo(),
            milestones: BTreeMap::new(),
            descriptions: BTreeMap::new(),
            issues: BTreeMap::new(),
            prs: BTreeMap::new(),
            branches: [("main".to_owned(), level("m0"))].into(),
            delete_merged_branches: false,
            checks: None,
            parents: BTreeMap::new(),
        }
    }
}

/// A write to a PR or a branch, or a comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Write {
    UpdateBranch {
        pr: u64,
        head: String,
    },
    Merge {
        pr: u64,
        head: String,
        method: MergeMethod,
    },
    Retarget {
        pr: u64,
        base: String,
    },
    CreateBranch {
        name: String,
        commit: String,
    },
    DeleteBranch {
        name: String,
    },
    MergeBranch {
        into: String,
        from: String,
    },
    CreatePr {
        number: u64,
        pr: NewPr,
    },
    EditBody {
        pr: u64,
        body: String,
    },
    EditTitle {
        pr: u64,
        title: String,
    },
    MarkReady {
        pr: u64,
    },
    ClosePr {
        pr: u64,
    },
    Comment {
        number: u64,
        body: String,
    },
}

impl State {
    /// Puts `issue` in, and its PRs with `Closes #n` in their texts.
    fn put(&mut self, mut issue: Issue) {
        for mut pr in std::mem::take(&mut issue.pull_requests) {
            // Another issue may have the same PR.
            let mut closes = closing_numbers(&pr.body);
            closes.insert(issue.number);
            if let Some(known) = self.prs.get(&pr.number) {
                closes.extend(closing_numbers(&known.body));
            }
            for number in closes.difference(&closing_numbers(&pr.body)) {
                let _ = write!(pr.body, "\nCloses #{number}");
            }
            self.prs.insert(pr.number, pr);
        }
        self.issues.insert(issue.number, issue);
    }

    /// The numbers of the PRs whose texts close `issue`.
    fn prs_of(&self, issue: u64) -> Vec<u64> {
        let mut prs = Vec::new();
        for pr in self.prs.values() {
            if closing_numbers(&pr.body).contains(&issue) {
                prs.push(pr.number);
            }
        }
        prs
    }

    fn pr(&mut self, number: u64) -> anyhow::Result<&mut PullRequest> {
        self.prs
            .get_mut(&number)
            .ok_or_else(|| refused(StatusCode::NOT_FOUND, format!("no PR #{number}")))
    }

    /// PR `number`, when it is open and its head is `head`.
    fn open_at(&mut self, number: u64, head: &str) -> anyhow::Result<&mut PullRequest> {
        let pr = self.pr(number)?;
        if pr.state != PrState::Open {
            return Err(refused(
                StatusCode::METHOD_NOT_ALLOWED,
                format!("PR #{number} is not open"),
            ));
        }
        if pr.head_commit != head {
            return Err(refused(
                StatusCode::CONFLICT,
                format!("PR #{number}'s head is {}, not {head}", pr.head_commit),
            ));
        }
        Ok(pr)
    }

    fn merge(&mut self, pr: u64) {
        let merged = self.prs.get_mut(&pr).unwrap();
        merged.state = PrState::Merged;
        merged.merged_at = Some(now_unix());
        let merged = merged.clone();
        if merged.base_branch == self.repo.default_branch {
            for number in closing_numbers(&merged.body) {
                if let Some(issue) = self.issues.get_mut(&number) {
                    issue.open = false;
                }
            }
        }
        if self.delete_merged_branches {
            self.branches.remove(&merged.head_branch);
            for other in self.prs.values_mut() {
                if other.state == PrState::Open && other.base_branch == merged.head_branch {
                    other.base_branch = merged.base_branch.clone();
                }
            }
        }
        if let Some(base) = self.branches.get(&merged.base_branch) {
            let head = format!("{}+#{pr}", base.head);
            self.prs.get_mut(&pr).unwrap().merge_commit = Some(head.clone());
            self.push(&merged.base_branch, &head);
        }
        self.grew(&merged.base_branch);
    }

    fn delete_branch(&mut self, name: &str) {
        self.branches.remove(name);
        for pr in self.prs.values_mut() {
            let on = pr.head_branch == name && !pr.from_fork || pr.base_branch == name;
            if pr.state == PrState::Open && on {
                pr.state = PrState::Closed;
            }
        }
    }

    /// `branch` got a commit: what merges into it is behind now, and a commit of the default
    /// branch is one the others lack.
    fn grew(&mut self, branch: &str) {
        for pr in self.prs.values_mut() {
            if pr.state == PrState::Open && pr.base_branch == branch {
                pr.behind = pr.behind.map(|behind| behind + 1);
            }
        }
        let default = branch == self.repo.default_branch;
        for (name, other) in &mut self.branches {
            match (name == branch, default) {
                (true, false) => other.ahead += 1,
                (false, true) => other.behind += 1,
                _ => {}
            }
        }
    }

    /// The head of `branch` is `head` now.
    fn push(&mut self, branch: &str, head: &str) {
        let mut before = None;
        if let Some(known) = self.branches.get_mut(branch) {
            before = Some(std::mem::replace(&mut known.head, head.to_owned()));
        }
        for pr in self.prs.values_mut() {
            if pr.state == PrState::Open && pr.head_branch == branch && !pr.from_fork {
                before = Some(std::mem::replace(&mut pr.head_commit, head.to_owned()));
                // Where no checks ran, none do now.
                if pr.ci != CiStatus::None || self.checks.is_some() {
                    pr.ci = CiStatus::Pending;
                }
            }
        }
        // A merge has said its two already.
        let parents = self.parents.entry(head.to_owned());
        parents.or_insert_with(|| before.into_iter().collect());
    }

    /// Commit `head` merges `other` into `own`.
    fn merges(&mut self, head: &str, own: &str, other: &str) {
        let parents = vec![own.to_owned(), other.to_owned()];
        self.parents.insert(head.to_owned(), parents);
    }
}

impl FakeGithub {
    /// A repository with this milestone.
    pub fn with(milestone: &str, issues: Vec<Issue>) -> Self {
        let fake = Self::default();
        fake.set(milestone, issues);
        fake
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Makes these the milestone's issues; it is there from now on.
    pub fn set(&self, milestone: &str, issues: Vec<Issue>) {
        let mut state = self.state();
        let number = state.milestones.len() as u64 + 1;
        state
            .milestones
            .entry(milestone.to_owned())
            .or_insert(number);
        state
            .issues
            .retain(|_, issue| issue.milestone.as_deref() != Some(milestone));
        for issue in issues {
            state.put(issue);
        }
    }

    /// Gives the milestone this description.
    pub fn describe(&self, milestone: &str, text: &str) {
        let mut state = self.state();
        let descriptions = &mut state.descriptions;
        descriptions.insert(milestone.to_owned(), text.to_owned());
    }

    /// Gives milestone `old` another title.
    pub fn rename(&self, old: &str, new: &str) {
        let mut state = self.state();
        let number = state
            .milestones
            .remove(old)
            .expect("the milestone is there");
        state.milestones.insert(new.to_owned(), number);
        for issue in state.issues.values_mut() {
            if issue.milestone.as_deref() == Some(old) {
                issue.milestone = Some(new.to_owned());
            }
        }
    }

    /// Changes issue `number` with its PRs, as GitHub would after a session's work.
    pub fn edit(&self, number: u64, change: impl FnOnce(&mut Issue)) {
        let mut state = self.state();
        let mut issue = state
            .issues
            .get(&number)
            .cloned()
            .unwrap_or_else(|| panic!("the fake has no issue #{number}"));
        let own = state.prs_of(number);
        issue.pull_requests = own.iter().map(|pr| state.prs[pr].clone()).collect();
        change(&mut issue);
        for pr in own {
            if !issue.pull_requests.iter().any(|kept| kept.number == pr) {
                state.prs.remove(&pr);
            }
        }
        state.put(issue);
    }

    /// The issue as it is now, also a closed one, without its PRs.
    pub fn issue(&self, number: u64) -> Issue {
        self.state().issues[&number].clone()
    }

    /// Adds or replaces a PR that belongs to the issues its text closes, if any.
    pub fn put_pr(&self, pr: PullRequest) {
        self.state().prs.insert(pr.number, pr);
    }

    /// Changes PR `number`.
    pub fn edit_pr(&self, number: u64, change: impl FnOnce(&mut PullRequest)) {
        change(self.state().pr(number).unwrap());
    }

    /// The PR as it is now, also a closed one.
    pub fn pr(&self, number: u64) -> PullRequest {
        self.state().prs[&number].clone()
    }

    /// Changes the repository's settings.
    pub fn edit_repo(&self, change: impl FnOnce(&mut Repo)) {
        let mut state = self.state();
        change(&mut state.repo);
        let default = state.repo.default_branch.clone();
        state.branches.entry(default).or_insert(level("m0"));
    }

    /// Somebody pushes a commit to `branch`: its head is `head` now.
    pub fn push(&self, branch: &str, head: &str) {
        let mut state = self.state();
        state.push(branch, head);
        state.grew(branch);
    }

    /// Somebody merges PR `pr`, whatever the driver thinks of it.
    pub fn merged(&self, pr: u64) {
        self.state().merge(pr);
    }

    /// Somebody deletes a branch on GitHub.
    pub fn branch_deleted(&self, name: &str) {
        self.state().delete_branch(name);
    }

    /// Adds a branch that is level with the default one.
    pub fn add_branch(&self, name: &str, head: &str) {
        self.state().branches.insert(name.to_owned(), level(head));
    }

    /// Changes branch `name`.
    pub fn edit_branch(&self, name: &str, change: impl FnOnce(&mut Branch)) {
        change(self.state().branches.get_mut(name).unwrap());
    }

    /// The branch as it is now, if it is there.
    pub fn branch(&self, name: &str) -> Option<Branch> {
        self.state().branches.get(name).cloned()
    }

    /// A merged PR's branch is deleted from now on, as a repository's settings can say.
    pub fn delete_merged_branches(&self) {
        self.state().delete_merged_branches = true;
    }

    /// From now on every PR has checks: they run while a snapshot is read once, then end with
    /// `result`. `None` lets those that run go on for good.
    pub fn run_checks(&self, result: Option<CiStatus>) {
        self.state().checks = result;
    }

    /// Merging `from` into `into` conflicts from now on, or no longer.
    pub fn conflict(&self, into: &str, from: &str, on: bool) {
        let branches = (into.to_owned(), from.to_owned());
        let mut conflicts = self.conflicts.lock().unwrap();
        if on {
            conflicts.insert(branches);
        } else {
            conflicts.remove(&branches);
        }
    }

    /// The next merge, new PR or comment gets through, but the connection is lost before the answer:
    /// from then on GitHub is offline.
    pub fn lose_connection(&self) {
        *self.breaks.lock().unwrap() = true;
    }

    /// The answer to a write that got through.
    fn answer<T>(&self, answer: T) -> anyhow::Result<T> {
        if !std::mem::take(&mut *self.breaks.lock().unwrap()) {
            return Ok(answer);
        }
        self.go_offline(true);
        Err(unreachable())
    }

    /// Nothing gets through to GitHub from now on, or it does again.
    pub fn go_offline(&self, offline: bool) {
        *self.offline.lock().unwrap() = offline;
    }

    fn reachable(&self) -> anyhow::Result<()> {
        if *self.offline.lock().unwrap() {
            return Err(unreachable());
        }
        Ok(())
    }

    /// The issues the driver assigned, in order.
    pub fn assigned(&self) -> Vec<u64> {
        self.assigned.lock().unwrap().clone()
    }

    /// Puts a comment by `author` on an issue or a PR.
    pub fn add_comment(&self, number: u64, author: &str, body: &str) {
        let comment = CommentText {
            author: Some(author.to_owned()),
            body: body.to_owned(),
        };
        self.others.lock().unwrap().push((number, comment));
    }

    /// Makes every hand-back fail with `error`, or work again.
    pub fn fail_hand_backs(&self, error: Option<&str>) {
        *self.unassign_error.lock().unwrap() = error.map(str::to_owned);
    }

    /// The labels the driver added, in order.
    pub fn labels_added(&self) -> Vec<(u64, String)> {
        self.labels_added.lock().unwrap().clone()
    }

    /// Sets the repository's labels.
    pub fn set_repo_labels(&self, names: &[&str]) {
        *self.repo_labels.lock().unwrap() = names.iter().map(|&n| n.to_owned()).collect();
    }

    /// The labels created in the repository, in order.
    pub fn labels_created(&self) -> Vec<NewLabel> {
        self.labels_created.lock().unwrap().clone()
    }

    /// The PR and branch writes and the comments the driver made, in order.
    pub fn writes(&self) -> Vec<Write> {
        self.writes.lock().unwrap().clone()
    }

    fn wrote(&self, write: Write) {
        self.writes.lock().unwrap().push(write);
    }

    /// Makes every merge of a PR fail with `error`, as GitHub refusing it.
    pub fn fail_merges(&self, error: &str) {
        *self.merge_error.lock().unwrap() = Some(error.to_owned());
    }

    /// Merges work again after [`Self::fail_merges`].
    pub fn allow_merges(&self) {
        *self.merge_error.lock().unwrap() = None;
    }

    /// Makes GitHub refuse to merge a branch into another with `error`, or do it again.
    pub fn refuse_branch_merges(&self, error: Option<&str>) {
        *self.branch_merge_error.lock().unwrap() = error.map(str::to_owned);
    }

    /// The rules of branch `branch` let a PR merge into it only with these methods, or cannot be
    /// read.
    pub fn allow_methods(&self, branch: &str, methods: Option<&[MergeMethod]>) {
        let methods = methods.map(<[MergeMethod]>::to_vec);
        let mut rules = self.methods.lock().unwrap();
        rules.insert(branch.to_owned(), methods);
    }

    /// Somebody makes the next PR that the driver merges go into `base`, right before GitHub
    /// merges it.
    pub fn move_at_the_merge(&self, base: &str) {
        *self.moves.lock().unwrap() = Some(base.to_owned());
    }

    /// Somebody merges PR `pr` after the driver's look at everything, right before it reads a PR
    /// alone.
    pub fn merges_meanwhile(&self, pr: u64) {
        *self.meanwhile.lock().unwrap() = Some(pr);
    }

    /// GitHub answers the next update of a branch before it is done: so many reads of the PR
    /// alone still show it as it was.
    pub fn update_late(&self, reads: u32) {
        *self.late.lock().unwrap() = reads;
    }

    /// Makes the next `count` retargets fail.
    pub fn fail_retargets(&self, count: u32) {
        *self.failing_retargets.lock().unwrap() = count;
    }

    /// How many snapshots were read.
    pub fn reads(&self) -> u32 {
        *self.reads.lock().unwrap()
    }

    /// The branches that any snapshot was asked for.
    pub fn asked(&self) -> BTreeSet<String> {
        self.asked.lock().unwrap().clone()
    }

    /// Makes every snapshot take `delay`. It shows what is there when it begins.
    pub fn slow_reads(&self, delay: Duration) {
        *self.read_delay.lock().unwrap() = delay;
    }

    /// Changes the labels of issue or PR `number`.
    fn edit_labels(
        &self,
        number: u64,
        change: impl FnOnce(&mut Vec<String>),
    ) -> anyhow::Result<()> {
        self.reachable()?;
        let mut state = self.state();
        let State { issues, prs, .. } = &mut *state;
        let labels = match (issues.get_mut(&number), prs.get_mut(&number)) {
            (Some(issue), _) => &mut issue.labels,
            (None, Some(pr)) => &mut pr.labels,
            (None, None) => {
                return Err(refused(StatusCode::NOT_FOUND, format!("no #{number}")));
            }
        };
        change(labels);
        Ok(())
    }

    fn edit_assignees(
        &self,
        issue: u64,
        change: impl FnOnce(&mut Vec<String>),
    ) -> anyhow::Result<()> {
        let mut state = self.state();
        let found = state.issues.get_mut(&issue);
        let found =
            found.ok_or_else(|| refused(StatusCode::NOT_FOUND, format!("no issue #{issue}")))?;
        change(&mut found.assignees);
        Ok(())
    }
}

/// GitHub answered, and said no.
fn refused(status: StatusCode, message: String) -> anyhow::Error {
    anyhow::Error::new(Failure {
        message,
        status: Some(status),
        offline: false,
    })
}

impl Github for FakeGithub {
    async fn snapshot(&self, branches: &[String]) -> anyhow::Result<Snapshot> {
        self.reachable()?;
        *self.reads.lock().unwrap() += 1;
        let names = branches.iter().cloned();
        self.asked.lock().unwrap().extend(names);
        let read = {
            let mut state = self.state();
            let open: Vec<&Issue> = state.issues.values().filter(|issue| issue.open).collect();
            let count = |title: &str, open: bool| {
                let of = |issue: &&Issue| {
                    issue.open == open && issue.milestone.as_deref() == Some(title)
                };
                state.issues.values().filter(of).count() as u32
            };
            let milestones = state.milestones.iter().map(|(title, number)| Milestone {
                number: *number,
                title: title.clone(),
                url: format!("https://github.com/o/r/milestone/{number}"),
                description: state.descriptions.get(title).cloned().unwrap_or_default(),
                open_issues: count(title, true),
                closed_issues: count(title, false),
                due: None,
            });
            let mut milestones: Vec<Milestone> = milestones.collect();
            milestones.sort_by_key(|milestone| milestone.number);
            // An issue the fake does not have is as open as the test says.
            let relations = |of: &[Relation]| -> Vec<Relation> {
                let now = |on: &Relation| {
                    let known = state.issues.get(&on.number);
                    known.map_or(on.open, |issue| issue.open)
                };
                let with = |on: &Relation| Relation {
                    open: now(on),
                    ..*on
                };
                of.iter().map(with).collect()
            };
            let issues = open.into_iter().map(|issue| Issue {
                target: state.repo.default_branch.clone(),
                blocked_by: relations(&issue.blocked_by),
                blocking: relations(&issue.blocking),
                ..issue.clone()
            });
            let prs = state.prs.values().filter(|pr| pr.state != PrState::Closed);
            let prs = prs.map(|pr| PullRequest {
                closes: match pr.base_branch == state.repo.default_branch {
                    true => closing_numbers(&pr.body).into_iter().collect(),
                    false => Vec::new(),
                },
                ..pr.clone()
            });
            let mut repo = state.repo.clone();
            if let Some(default) = state.branches.get(&repo.default_branch) {
                repo.default_head = default.head.clone();
            }
            let asked = |(name, _): &(&String, &Branch)| branches.contains(name);
            let found = state.branches.iter().filter(asked);
            let read = Snapshot {
                repo,
                milestones,
                issues: issues.collect(),
                prs: prs.collect(),
                branches: found.map(|(n, b)| (n.clone(), b.clone())).collect(),
                at: now_unix(),
            };
            if let Some(result) = state.checks {
                for pr in state.prs.values_mut() {
                    if pr.state == PrState::Open && pr.ci == CiStatus::Pending {
                        pr.ci = result;
                    }
                }
            }
            read
        };
        let delay = *self.read_delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(read)
    }

    async fn assign(&self, issue: u64, login: &str) -> anyhow::Result<()> {
        self.reachable()?;
        self.assigned.lock().unwrap().push(issue);
        self.edit_assignees(issue, |assignees| {
            if !assignees.iter().any(|assignee| assignee == login) {
                assignees.push(login.to_owned());
            }
        })
    }

    async fn unassign(&self, issue: u64, login: &str) -> anyhow::Result<()> {
        self.reachable()?;
        if let Some(error) = self.unassign_error.lock().unwrap().clone() {
            bail!("{error}");
        }
        self.edit_assignees(issue, |assignees| assignees.retain(|a| a != login))
    }

    async fn remove_label(&self, issue: u64, label: &str) -> anyhow::Result<()> {
        self.edit_labels(issue, |labels| {
            labels.retain(|other| !other.eq_ignore_ascii_case(label));
        })
    }

    async fn add_label(&self, issue: u64, label: &str) -> anyhow::Result<()> {
        self.edit_labels(issue, |labels| {
            if !labels.iter().any(|other| other.eq_ignore_ascii_case(label)) {
                labels.push(label.to_owned());
            }
        })?;
        let mut added = self.labels_added.lock().unwrap();
        added.push((issue, label.to_owned()));
        Ok(())
    }

    async fn comment(&self, number: u64, body: &str) -> anyhow::Result<()> {
        self.reachable()?;
        let author = {
            let mut state = self.state();
            let gone = || refused(StatusCode::NOT_FOUND, format!("no #{number}"));
            let issue = state.issues.get_mut(&number).ok_or_else(gone)?;
            // The owner wrote it, and the driver writes from their account.
            let author = issue.author.clone().unwrap_or_default();
            issue.comment_count += 1;
            issue.comment_authors.push(author.clone());
            author
        };
        self.add_comment(number, &author, body);
        self.wrote(Write::Comment {
            number,
            body: body.to_owned(),
        });
        self.answer(())
    }

    async fn recent_comments(&self, number: u64) -> anyhow::Result<Vec<CommentText>> {
        self.reachable()?;
        let on = |&&(other, _): &&(u64, CommentText)| other == number;
        let others = self.others.lock().unwrap();
        Ok(others.iter().filter(on).map(|(_, c)| c.clone()).collect())
    }

    async fn labels(&self) -> anyhow::Result<Vec<String>> {
        self.reachable()?;
        Ok(self.repo_labels.lock().unwrap().clone())
    }

    async fn create_label(&self, label: &NewLabel) -> anyhow::Result<()> {
        self.reachable()?;
        let mut names = self.repo_labels.lock().unwrap();
        if names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&label.name))
        {
            return Err(refused(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("label {:?} already exists", label.name),
            ));
        }
        names.push(label.name.clone());
        self.labels_created.lock().unwrap().push(label.clone());
        Ok(())
    }

    async fn create_branch(&self, name: &str, commit: &str) -> anyhow::Result<()> {
        self.reachable()?;
        let mut state = self.state();
        if state.branches.contains_key(name) || name == state.repo.default_branch {
            return Err(refused(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Reference already exists".to_owned(),
            ));
        }
        state.branches.insert(name.to_owned(), level(commit));
        self.wrote(Write::CreateBranch {
            name: name.to_owned(),
            commit: commit.to_owned(),
        });
        Ok(())
    }

    async fn delete_branch(&self, name: &str) -> anyhow::Result<()> {
        self.reachable()?;
        self.state().delete_branch(name);
        self.wrote(Write::DeleteBranch {
            name: name.to_owned(),
        });
        Ok(())
    }

    async fn merge_branch(&self, into: &str, from: &str) -> anyhow::Result<BranchMerge> {
        self.reachable()?;
        self.wrote(Write::MergeBranch {
            into: into.to_owned(),
            from: from.to_owned(),
        });
        if let Some(error) = self.branch_merge_error.lock().unwrap().clone() {
            return Err(refused(StatusCode::FORBIDDEN, error));
        }
        let conflict = (into.to_owned(), from.to_owned());
        if self.conflicts.lock().unwrap().contains(&conflict) {
            return Ok(BranchMerge::Conflict);
        }
        let mut state = self.state();
        let default = from == state.repo.default_branch;
        let gone = || refused(StatusCode::NOT_FOUND, format!("no branch {into}"));
        let branch = state.branches.get_mut(into).ok_or_else(gone)?;
        if default && branch.behind == 0 {
            return Ok(BranchMerge::Nothing);
        }
        let head = format!("{}+{from}", branch.head);
        if default {
            branch.behind = 0;
        }
        state.push(into, &head);
        state.grew(into);
        if default {
            for pr in state.prs.values_mut() {
                if pr.head_branch == into && pr.base_branch == from {
                    pr.behind = Some(0);
                }
            }
        }
        Ok(BranchMerge::Merged)
    }

    async fn create_pr(&self, pr: &NewPr) -> anyhow::Result<u64> {
        self.reachable()?;
        let mut state = self.state();
        let last = |numbers: Option<&u64>| numbers.copied().unwrap_or(0);
        let number =
            1 + last(state.prs.keys().next_back()).max(last(state.issues.keys().next_back()));
        let checks = state.checks;
        let head = state.branches.get(&pr.head);
        let head = head.map_or("abc123", |branch| &branch.head).to_owned();
        state.prs.insert(
            number,
            PullRequest {
                title: pr.title.clone(),
                body: pr.body.clone(),
                draft: pr.draft,
                head_branch: pr.head.clone(),
                head_commit: head,
                base_branch: pr.base.clone(),
                ci: match checks {
                    Some(_) => CiStatus::Pending,
                    None => CiStatus::None,
                },
                ..green_pr(number)
            },
        );
        self.wrote(Write::CreatePr {
            number,
            pr: pr.clone(),
        });
        self.answer(number)
    }

    async fn edit_pr_body(&self, pr: u64, body: &str) -> anyhow::Result<()> {
        self.reachable()?;
        self.state().pr(pr)?.body = body.to_owned();
        self.wrote(Write::EditBody {
            pr,
            body: body.to_owned(),
        });
        Ok(())
    }

    async fn edit_pr_title(&self, pr: u64, title: &str) -> anyhow::Result<()> {
        self.reachable()?;
        self.state().pr(pr)?.title = title.to_owned();
        self.wrote(Write::EditTitle {
            pr,
            title: title.to_owned(),
        });
        Ok(())
    }

    async fn mark_ready(&self, pr: u64) -> anyhow::Result<()> {
        self.reachable()?;
        self.state().pr(pr)?.draft = false;
        self.wrote(Write::MarkReady { pr });
        Ok(())
    }

    async fn closed_pr(&self, head: &str) -> anyhow::Result<Option<u64>> {
        self.reachable()?;
        let state = self.state();
        let closed = |pr: &&PullRequest| pr.state == PrState::Closed && pr.head_branch == head;
        Ok(state.prs.values().rfind(closed).map(|pr| pr.number))
    }

    async fn close_pr(&self, pr: u64) -> anyhow::Result<()> {
        self.reachable()?;
        self.state().pr(pr)?.state = PrState::Closed;
        self.wrote(Write::ClosePr { pr });
        Ok(())
    }

    async fn update_branch(&self, pr: u64, head: &str) -> anyhow::Result<()> {
        self.reachable()?;
        self.wrote(Write::UpdateBranch {
            pr,
            head: head.to_owned(),
        });
        let mut state = self.state();
        let default = state.repo.default_branch.clone();
        let pr = state.open_at(pr, head)?;
        pr.merge_state = MergeState::Clean;
        pr.behind = Some(0);
        let (branch, base) = (pr.head_branch.clone(), pr.base_branch.clone());
        let before = pr.head_commit.clone();
        let head = format!("{before}+{base}");
        let of_base = state.branches.get(&base);
        let of_base = of_base.map_or_else(String::new, |base| base.head.clone());
        state.merges(&head, &before, &of_base);
        state.push(&branch, &head);
        if let Some(branch) = state.branches.get_mut(&branch) {
            branch.ahead += 1;
            if base == default {
                branch.behind = 0;
            }
        }
        Ok(())
    }

    async fn retarget(&self, pr: u64, base: &str) -> anyhow::Result<()> {
        self.reachable()?;
        self.wrote(Write::Retarget {
            pr,
            base: base.to_owned(),
        });
        let mut failing = self.failing_retargets.lock().unwrap();
        if *failing > 0 {
            *failing -= 1;
            bail!("GitHub is down");
        }
        self.state().pr(pr)?.base_branch = base.to_owned();
        Ok(())
    }

    async fn pr_now(&self, pr: u64) -> anyhow::Result<PrNow> {
        self.reachable()?;
        if let Some(merged) = self.meanwhile.lock().unwrap().take() {
            self.merged(merged);
        }
        let mut state = self.state();
        let found = state.pr(pr)?.clone();
        let parents = state.parents.get(&found.head_commit);
        let mut now = PrNow {
            state: found.state,
            base_branch: found.base_branch,
            head_parents: parents.cloned().unwrap_or_default(),
            head_commit: found.head_commit,
        };
        let mut late = self.late.lock().unwrap();
        if *late > 0
            && let [before, _] = now.head_parents.as_slice()
        {
            *late -= 1;
            now.head_commit = before.clone();
            now.head_parents = Vec::new();
        }
        Ok(now)
    }

    async fn branch_methods(&self, branch: &str) -> anyhow::Result<Vec<MergeMethod>> {
        self.reachable()?;
        match self.methods.lock().unwrap().get(branch) {
            Some(None) => bail!("GitHub does not show the rules"),
            Some(Some(methods)) => Ok(methods.clone()),
            None => Ok(repo().methods),
        }
    }

    async fn merge(&self, pr: u64, head: &str, method: MergeMethod) -> anyhow::Result<()> {
        self.reachable()?;
        self.wrote(Write::Merge {
            pr,
            head: head.to_owned(),
            method,
        });
        if let Some(error) = self.merge_error.lock().unwrap().clone() {
            return Err(refused(StatusCode::METHOD_NOT_ALLOWED, error));
        }
        let mut state = self.state();
        let found = state.open_at(pr, head)?;
        if let Some(base) = self.moves.lock().unwrap().take() {
            found.base_branch = base;
        }
        let rules = self.methods.lock().unwrap();
        if let Some(Some(allowed)) = rules.get(&found.base_branch)
            && !allowed.contains(&method)
        {
            let error = format!("{} merges are not allowed", method.as_str());
            return Err(refused(StatusCode::METHOD_NOT_ALLOWED, error));
        }
        state.merge(pr);
        self.answer(())
    }
}

/// The error of a call that did not reach GitHub, or whose answer got lost.
fn unreachable() -> anyhow::Error {
    anyhow::Error::new(Failure {
        message: "cannot reach GitHub: the fake is offline".to_owned(),
        status: None,
        offline: true,
    })
}

/// `o/r`, where the owner may do everything.
pub fn repo() -> Repo {
    Repo {
        name: "o/r".to_owned(),
        default_branch: "main".to_owned(),
        default_head: "m0".to_owned(),
        can_push: true,
        methods: vec![MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase],
    }
}

/// A branch at `head` that is level with the default one.
pub fn level(head: &str) -> Branch {
    Branch {
        head: head.to_owned(),
        behind: 0,
        ahead: 0,
    }
}

/// A read of [`repo`] with these issues and PRs, as it comes from GitHub: not linked yet.
pub fn snapshot(issues: Vec<Issue>, prs: Vec<PullRequest>) -> Snapshot {
    Snapshot {
        repo: repo(),
        milestones: Vec::new(),
        issues,
        prs,
        branches: BTreeMap::new(),
        at: 0,
    }
}

/// An open, unassigned issue by `owner` in milestone `M1`, without labels, comments,
/// relations or PRs: ready as it stands.
pub fn issue(number: u64, owner: &str) -> Issue {
    Issue {
        number,
        title: format!("Issue {number}"),
        url: format!("https://github.com/o/r/issues/{number}"),
        body: String::new(),
        open: true,
        milestone: Some("M1".to_owned()),
        author: Some(owner.to_owned()),
        assignees: Vec::new(),
        labels: Vec::new(),
        comment_authors: Vec::new(),
        comment_count: 0,
        blocked_by: Vec::new(),
        blocked_elsewhere: Vec::new(),
        blocking: Vec::new(),
        pull_requests: Vec::new(),
        target: "main".to_owned(),
        landed: false,
    }
}

/// An open, green, non-draft PR by `owner` without review threads, mergeable into main.
pub fn green_pr(number: u64) -> PullRequest {
    PullRequest {
        number,
        url: format!("https://github.com/o/r/pull/{number}"),
        title: format!("PR {number}"),
        body: String::new(),
        author: Some("owner".to_owned()),
        state: PrState::Open,
        draft: false,
        from_fork: false,
        head_branch: format!("issue/{number}"),
        head_commit: "abc123".to_owned(),
        base_branch: "main".to_owned(),
        closes: Vec::new(),
        additions: 10,
        deletions: 2,
        changed_files: 3,
        merged_at: None,
        merge_commit: None,
        labels: Vec::new(),
        ci: CiStatus::Success,
        resolved_threads: 0,
        unresolved_threads: 0,
        findings: Vec::new(),
        reviewers: Vec::new(),
        comment_authors: Vec::new(),
        merge_state: MergeState::Clean,
        behind: Some(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUND: &str = "milestone/m1";

    /// Issue 1 with PR 9, which merges into `base`.
    fn with_pr(base: &str) -> FakeGithub {
        let mut own = issue(1, "owner");
        own.pull_requests = vec![PullRequest {
            base_branch: base.to_owned(),
            head_branch: "feat/a".to_owned(),
            ..green_pr(9)
        }];
        let github = FakeGithub::with("M1", vec![own]);
        github.add_branch("feat/a", "abc123");
        github.add_branch(ROUND, "r1");
        github
    }

    async fn read(github: &FakeGithub) -> Snapshot {
        github
            .snapshot(&[ROUND.to_owned(), "feat/a".to_owned()])
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn github_links_only_a_pr_into_the_default_branch() {
        assert_eq!(read(&with_pr("main")).await.prs[0].closes, [1]);
        let read = read(&with_pr(ROUND)).await;
        assert_eq!(read.prs[0].closes, [0; 0]);
        assert_eq!(closing_numbers(&read.prs[0].body), [1].into());
    }

    #[tokio::test]
    async fn a_merge_into_the_default_branch_closes_the_issue_and_may_delete_the_branch() {
        let github = with_pr("main");
        github.delete_merged_branches();
        github.merge(9, "abc123", MergeMethod::Merge).await.unwrap();
        let after = read(&github).await;
        assert!(after.issue(1).is_none());
        assert_eq!(after.pr(9).unwrap().state, PrState::Merged);
        assert!(!after.branches.contains_key("feat/a"));
        assert_eq!(after.branches[ROUND].behind, 1);
        assert_eq!(after.milestone("M1").unwrap().closed_issues, 1);
    }

    #[tokio::test]
    async fn a_merge_into_a_round_leaves_the_issue_open() {
        let github = with_pr(ROUND);
        github.merge(9, "abc123", MergeMethod::Merge).await.unwrap();
        let after = read(&github).await;
        assert!(after.issue(1).is_some());
        assert!(after.branches.contains_key("feat/a"));
        assert_eq!(after.branches[ROUND].ahead, 1);
    }

    #[tokio::test]
    async fn merging_a_branch_says_what_came_of_it() {
        let github = with_pr(ROUND);
        assert_eq!(
            github.merge_branch(ROUND, "main").await.unwrap(),
            BranchMerge::Nothing
        );
        github.edit_branch(ROUND, |branch| branch.behind = 2);
        github.conflict(ROUND, "main", true);
        assert_eq!(
            github.merge_branch(ROUND, "main").await.unwrap(),
            BranchMerge::Conflict
        );
        assert_eq!(github.branch(ROUND).unwrap().behind, 2);
        github.conflict(ROUND, "main", false);
        assert_eq!(
            github.merge_branch(ROUND, "main").await.unwrap(),
            BranchMerge::Merged
        );
        assert_eq!(github.branch(ROUND).unwrap().behind, 0);
        assert_eq!(github.pr(9).behind, Some(1), "the PR lacks the merge");
    }

    #[tokio::test]
    async fn a_new_pr_goes_from_draft_to_ready_to_closed() {
        let github = with_pr(ROUND);
        let new = NewPr {
            head: ROUND.to_owned(),
            base: "main".to_owned(),
            title: "M1".to_owned(),
            body: "Closes #1".to_owned(),
            draft: true,
        };
        let number = github.create_pr(&new).await.unwrap();
        assert_eq!(number, 10);
        github.edit_pr_body(number, "Later").await.unwrap();
        github.edit_pr_title(number, "M1, later").await.unwrap();
        github.mark_ready(number).await.unwrap();
        let opened = read(&github).await.pr(number).unwrap().clone();
        assert_eq!((opened.draft, opened.body.as_str()), (false, "Later"));
        assert_eq!(opened.title, "M1, later");
        assert_eq!(opened.head_commit, "r1");
        github.close_pr(number).await.unwrap();
        assert!(read(&github).await.pr(number).is_none());
        assert_eq!(github.writes().len(), 5);
    }

    #[tokio::test]
    async fn a_label_goes_on_an_issue_or_a_pr_once() {
        let github = with_pr("main");
        for number in [1, 1, 9] {
            github.add_label(number, "needs-design").await.unwrap();
        }
        let after = read(&github).await;
        assert_eq!(after.issues[0].labels, ["needs-design"]);
        assert_eq!(after.prs[0].labels, ["needs-design"]);
        assert_eq!(github.labels_added().len(), 3);
        github.remove_label(9, "Needs-Design").await.unwrap();
        assert!(github.pr(9).labels.is_empty());
        assert!(github.add_label(77, "x").await.is_err());
    }

    #[tokio::test]
    async fn offline_nothing_gets_through() {
        let github = with_pr("main");
        github.go_offline(true);
        assert!(is_offline(&github.snapshot(&[]).await.unwrap_err()));
        assert!(is_offline(&github.assign(1, "owner").await.unwrap_err()));
        github.go_offline(false);
        github.fail_merges("405 not mergeable");
        let refused = github.merge(9, "abc123", MergeMethod::Merge).await;
        assert!(!is_offline(&refused.unwrap_err()));
        assert_eq!(github.reads(), 0);
    }
}
