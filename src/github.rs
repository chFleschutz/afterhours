//! GitHub access: one read of the whole repository ([`Github::snapshot`]) and the driver's own
//! writes.
//!
//! The pipeline depends on the [`Github`] trait only. [`GraphqlGithub`] is the real
//! implementation: GraphQL for reads and REST for writes, with the token from `gh auth token`.
//! [`Reader`] shares reads between everyone who asks, and [`link_prs`] says which PR belongs to
//! which issue. Tests use [`fake::FakeGithub`] and never call the network.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::mem;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use reqwest::{Method, StatusCode, Url, header::HeaderMap};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::clock::now_unix;
use crate::quiet;

mod checks;
#[cfg(test)]
pub mod fake;
mod link;
mod reader;
mod remark;

pub(crate) use link::is_closing_word;
pub use link::{Known, closing_numbers, link_prs};
pub use reader::Reader;
pub use remark::{Remark, beginning};

/// The repository as one read of it found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub repo: Repo,
    /// The open milestones: those with a due date first, the earliest one first, then the
    /// others in the order they were made.
    pub milestones: Vec<Milestone>,
    /// Every open issue, by number. One that is not here is closed or gone.
    pub issues: Vec<Issue>,
    /// The open PRs, the newest merged ones, every one merged into an asked branch and the last
    /// one merged out of it, by number. One that the run log knows as open and that is not here
    /// was closed without a merge.
    pub prs: Vec<PullRequest>,
    /// Those of the asked branches that exist, by name.
    pub branches: BTreeMap<String, Branch>,
    /// When the read began, in Unix seconds.
    pub at: u64,
}

impl Snapshot {
    /// The open issue with this number.
    pub fn issue(&self, number: u64) -> Option<&Issue> {
        self.issues.iter().find(|issue| issue.number == number)
    }

    pub fn pr(&self, number: u64) -> Option<&PullRequest> {
        self.prs.iter().find(|pr| pr.number == number)
    }

    /// The open milestone with this title.
    pub fn milestone(&self, title: &str) -> Option<&Milestone> {
        let mut milestones = self.milestones.iter();
        milestones.find(|milestone| milestone.title == title)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// `owner/name` as GitHub spells it.
    pub name: String,
    pub default_branch: String,
    /// The commit the default branch points at.
    pub default_head: String,
    /// Whether the signed-in account may push to it. Nobody may push to an archived one.
    pub can_push: bool,
    /// The merge methods the repository allows, the one the driver prefers first: a merge
    /// commit, then squash, then rebase.
    pub methods: Vec<MergeMethod>,
}

/// An open milestone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Milestone {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// Its text. Data only: [`crate::picker::against_running`] takes numbers and names from it, and
    /// none of it goes into a prompt or onto the page.
    pub description: String,
    pub open_issues: u32,
    pub closed_issues: u32,
    /// Unix seconds.
    pub due: Option<u64>,
}

/// A branch compared with the default one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// The commit it points at.
    pub head: String,
    /// How many commits of the default branch it lacks.
    pub behind: u32,
    /// How many commits it has that the default branch lacks.
    pub ahead: u32,
}

/// A comment as [`Github::recent_comments`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentText {
    /// The author's login; `None` for a deleted account.
    pub author: Option<String>,
    pub body: String,
}

/// An issue with everything the picker and the window read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// The issue's text; its `Branch` line names the branch (see `ISSUE-FORMAT.md`).
    pub body: String,
    pub open: bool,
    /// Title of the issue's milestone.
    pub milestone: Option<String>,
    /// Login of the author; `None` when the account was deleted.
    pub author: Option<String>,
    pub assignees: Vec<String>,
    pub labels: Vec<String>,
    /// Logins of the comments' authors, oldest first (`ghost` for deleted accounts); the
    /// last 100 at most.
    pub comment_authors: Vec<String>,
    /// How many comments the issue has, all of them.
    pub comment_count: u32,
    /// GitHub's native "Blocked by" relations of this issue, those with issues of this repository.
    pub blocked_by: Vec<Relation>,
    /// The open issues of other repositories that block it, as `owner/name#7`.
    pub blocked_elsewhere: Vec<String>,
    /// The open issues this one blocks (the other side of their "Blocked by").
    pub blocking: Vec<Relation>,
    /// The PRs that belong to this issue, open or merged. [`link_prs`] fills it in.
    pub pull_requests: Vec<PullRequest>,
    /// The branch its PR merges into: the default branch, or the round's. [`link_prs`] knows
    /// the rounds.
    pub target: String,
    /// It is open, and a PR of it merged into the open round of its milestone. [`link_prs`]
    /// sets it.
    pub landed: bool,
}

impl Issue {
    pub fn has_label(&self, name: &str) -> bool {
        self.labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(name))
    }
}

/// The other end of a dependency relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Relation {
    pub number: u64,
    pub open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub body: String,
    /// Login of the PR's author; `None` when the account was deleted.
    pub author: Option<String>,
    pub state: PrState,
    pub draft: bool,
    /// Its head branch is in another repository.
    pub from_fork: bool,
    pub head_branch: String,
    pub head_commit: String,
    /// The branch the PR merges into.
    pub base_branch: String,
    /// The issues of this repository it belongs to. GitHub's own link knows only those of a PR
    /// into the default branch; [`link_prs`] adds the others.
    pub closes: Vec<u64>,
    pub additions: u32,
    pub deletions: u32,
    pub changed_files: u32,
    /// When it merged, in Unix seconds.
    pub merged_at: Option<u64>,
    /// The commit its merge left on the base branch: a merge commit, a squash, or the last one of
    /// a rebase.
    pub merge_commit: Option<String>,
    pub labels: Vec<String>,
    /// CI on the head commit.
    pub ci: CiStatus,
    pub resolved_threads: u32,
    pub unresolved_threads: u32,
    // What follows is read for open PRs only.
    /// What the oldest of the unresolved threads begin with, then every review and comment with a
    /// text, whoever wrote it.
    pub findings: Vec<Remark>,
    /// Logins of those who reviewed it or commented on its lines, each of them maybe several
    /// times (`ghost` for deleted accounts). An approval without a word does not count. Apart
    /// from the comments, whose number says which are new.
    pub reviewers: Vec<String>,
    /// Logins of the comments' authors, oldest first (`ghost` for deleted accounts); the last
    /// 100 at most.
    pub comment_authors: Vec<String>,
    pub merge_state: MergeState,
    /// How many commits of its base branch the head lacks. GitHub reports
    /// [`MergeState::Behind`] only under strict branch protection, so the driver compares
    /// the two itself. `None` when it could not, or for a PR that is not open.
    pub behind: Option<u32>,
}

impl PullRequest {
    pub fn has_label(&self, name: &str) -> bool {
        self.labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    /// Closed without a merge. A [`Snapshot`] leaves these out.
    Closed,
    Merged,
}

/// The combined status of the checks on a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiStatus {
    /// No checks reported.
    None,
    Pending,
    Success,
    Failure,
}

/// GitHub's `mergeStateStatus`: whether the PR can merge as it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeState {
    Clean,
    Behind,
    Blocked,
    Dirty,
    Draft,
    HasHooks,
    Unstable,
    Unknown,
}

/// How the driver merges a PR: GitHub's `merge_method`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeMethod {
    /// A merge commit.
    #[default]
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

/// What came of [`Github::merge_branch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchMerge {
    /// GitHub made a merge commit.
    Merged,
    /// The branch had everything already.
    Nothing,
    /// The two do not go together: nothing changed.
    Conflict,
}

/// A PR at this very moment, from [`Github::pr_now`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrNow {
    pub state: PrState,
    pub base_branch: String,
    pub head_commit: String,
    /// The commits its head was made from: a merge has two, the branch's own one first.
    pub head_parents: Vec<String>,
}

/// A PR to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPr {
    /// The branch with the changes.
    pub head: String,
    /// The branch it merges into.
    pub base: String,
    pub title: String,
    pub body: String,
    /// It becomes ready with [`Github::mark_ready`].
    pub draft: bool,
}

/// What the pipeline reads from and writes to GitHub. [`is_offline`] tells from an error
/// whether GitHub was away or refused.
pub trait Github: Send + Sync + 'static {
    /// The whole repository, with these branches. Go through [`Reader`], which shares reads.
    fn snapshot(
        &self,
        branches: &[String],
    ) -> impl Future<Output = anyhow::Result<Snapshot>> + Send;

    /// Assigns the issue to `login`: the driver's claim.
    fn assign(&self, issue: u64, login: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Takes `login` off the issue's assignees; one who is not assigned is fine.
    fn unassign(&self, issue: u64, login: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Removes a label from an issue or a PR; a label it does not have is fine.
    fn remove_label(
        &self,
        issue: u64,
        label: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Adds a label to an issue or a PR; a label it already has is fine.
    fn add_label(&self, issue: u64, label: &str)
    -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Comments on an issue or a PR, from the owner's account like everything the driver writes.
    fn comment(&self, number: u64, body: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// The newest comments on an issue or a PR, oldest first.
    fn recent_comments(
        &self,
        number: u64,
    ) -> impl Future<Output = anyhow::Result<Vec<CommentText>>> + Send;

    /// The names of the repository's labels.
    fn labels(&self) -> impl Future<Output = anyhow::Result<Vec<String>>> + Send;

    /// Creates a label in the repository.
    fn create_label(&self, label: &NewLabel) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Makes branch `name` point at `commit`. A name that exists is an error.
    fn create_branch(
        &self,
        name: &str,
        commit: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Deletes branch `name`; one that is gone already is fine.
    fn delete_branch(&self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Merges branch `from` into branch `into`.
    fn merge_branch(
        &self,
        into: &str,
        from: &str,
    ) -> impl Future<Output = anyhow::Result<BranchMerge>> + Send;

    /// Opens a PR and returns its number. Where GitHub allows no drafts (a private repository
    /// on the free plan), it is ready at once.
    fn create_pr(&self, pr: &NewPr) -> impl Future<Output = anyhow::Result<u64>> + Send;

    /// Replaces the text of PR `pr`.
    fn edit_pr_body(&self, pr: u64, body: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Replaces the title of PR `pr`.
    fn edit_pr_title(
        &self,
        pr: u64,
        title: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Makes a draft ready for review; one that is ready already is fine.
    fn mark_ready(&self, pr: u64) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// The newest PR from branch `head` that was closed without a merge. A [`Snapshot`] has none
    /// of these.
    fn closed_pr(&self, head: &str) -> impl Future<Output = anyhow::Result<Option<u64>>> + Send;

    /// Closes PR `pr` without a merge.
    fn close_pr(&self, pr: u64) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Merges its base branch into PR `pr` (GitHub's update-branch), only while its head is still
    /// `head`.
    fn update_branch(&self, pr: u64, head: &str)
    -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Makes PR `pr` merge into `base` instead of the branch it was opened against.
    fn retarget(&self, pr: u64, base: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// PR `pr` alone, as it is now: a [`Snapshot`] takes a while, and the PR may change in it.
    fn pr_now(&self, pr: u64) -> impl Future<Output = anyhow::Result<PrNow>> + Send;

    /// The methods that the rules of branch `branch` let a PR merge into it with.
    fn branch_methods(
        &self,
        branch: &str,
    ) -> impl Future<Output = anyhow::Result<Vec<MergeMethod>>> + Send;

    /// Merges PR `pr` with `method`, only while its head is still `head`. Never forced:
    /// GitHub refuses a PR it does not report as mergeable, and so does this.
    fn merge(
        &self,
        pr: u64,
        head: &str,
        method: MergeMethod,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// A label to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLabel {
    pub name: String,
    /// Six hex digits, without `#`.
    pub color: String,
    pub description: String,
}

/// Why GitHub did not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    message: String,
    /// GitHub's answer; `None` when there was none, or one of GraphQL's own errors.
    status: Option<StatusCode>,
    /// GitHub was out of reach, down, or takes no more requests for now: the same request may
    /// work later. Otherwise it refused.
    offline: bool,
}

impl Failure {
    fn unreachable(error: reqwest::Error) -> Self {
        Self {
            // Without the URL, which says nothing to the owner.
            message: format!(
                "cannot reach GitHub: {:#}",
                anyhow::Error::new(error.without_url())
            ),
            status: None,
            offline: true,
        }
    }

    /// `error` for everyone who waited for the same read.
    fn shared(error: &anyhow::Error) -> Self {
        Self {
            message: format!("{error:#}"),
            status: status_of(error),
            offline: is_offline(error),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// Whether `error` came about because GitHub was away: out of reach, too slow, down or out of
/// requests for now. Otherwise GitHub refused, and asking again changes nothing.
pub fn is_offline(error: &anyhow::Error) -> bool {
    failure_in(error).is_some_and(|failure| failure.offline)
}

fn status_of(error: &anyhow::Error) -> Option<StatusCode> {
    failure_in(error)?.status
}

fn failure_in(error: &anyhow::Error) -> Option<&Failure> {
    error.chain().find_map(|cause| cause.downcast_ref())
}

/// What an answer that is no success means.
fn refusal(status: StatusCode, headers: &HeaderMap, body: &str) -> Failure {
    let message = error_message(body);
    let spent = headers
        .get("x-ratelimit-remaining")
        .is_some_and(|left| left == "0");
    // GitHub answers 403 for a spent rate limit too.
    let limited = status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::FORBIDDEN
            && (spent
                || headers.contains_key("retry-after")
                || message.to_lowercase().contains("rate limit"));
    Failure {
        message: format!("GitHub answered {status}: {message}"),
        status: Some(status),
        offline: limited || status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT,
    }
}

/// The `message` of GitHub's JSON error body with those of its `errors`, else the start of the
/// body: an outage answers with a whole HTML page, which is no reason to show.
fn error_message(body: &str) -> String {
    let Ok(error) = serde_json::from_str::<Value>(body) else {
        return match body.trim_start().starts_with('<') {
            true => "an HTML page".to_owned(),
            false => body.trim().chars().take(200).collect(),
        };
    };
    let Some(message) = error["message"].as_str() else {
        return body.trim().chars().take(200).collect();
    };
    let more = error["errors"].as_array().into_iter().flatten();
    let more = more.filter_map(|error| error["message"].as_str().or(error.as_str()));
    let mut message = message.to_owned();
    for (index, reason) in more.enumerate() {
        message.push_str(if index == 0 { ": " } else { ", " });
        message.push_str(reason);
    }
    message
}

/// The login `gh` is signed in as: the default owner.
pub async fn gh_login() -> anyhow::Result<String> {
    gh(&["api", "user", "--jq", ".login"]).await
}

async fn gh_token() -> anyhow::Result<String> {
    gh(&["auth", "token"]).await
}

async fn gh(args: &[&str]) -> anyhow::Result<String> {
    let output = quiet::command("gh")
        .args(args)
        .output()
        .await
        .context("cannot run `gh`; is the GitHub CLI installed and on PATH?")?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::Error::new(Failure {
            message: format!("`gh {}` failed: {}", args.join(" "), said.trim()),
            status: None,
            // Its own words without a network.
            offline: said.contains("error connecting to"),
        }));
    }
    let text = String::from_utf8(output.stdout)?.trim().to_owned();
    if text.is_empty() {
        bail!("`gh {}` printed nothing", args.join(" "));
    }
    Ok(text)
}

const API_URL: &str = "https://api.github.com";

/// The real [`Github`]: GraphQL and REST over `reqwest`, token from `gh auth token`.
pub struct GraphqlGithub {
    http: reqwest::Client,
    owner: String,
    name: String,
    token: tokio::sync::Mutex<String>,
}

impl GraphqlGithub {
    /// Connects to `repo` (`owner/name`), reading the token from `gh auth token`.
    pub async fn connect(repo: &str) -> anyhow::Result<Self> {
        let (owner, name) = repo
            .split_once('/')
            .filter(|(owner, name)| !owner.is_empty() && !name.is_empty())
            .ok_or_else(|| anyhow!("a repository must be owner/name, got {repo:?}"))?;
        Ok(Self {
            http: reqwest::Client::builder()
                .user_agent(concat!("afterhours/", env!("CARGO_PKG_VERSION")))
                // A connection that hangs must not hold the driver up for good.
                .timeout(Duration::from_secs(60))
                .connect_timeout(Duration::from_secs(15))
                .build()?,
            owner: owner.to_owned(),
            name: name.to_owned(),
            token: tokio::sync::Mutex::new(gh_token().await?),
        })
    }

    /// Runs one GraphQL query about the repository. Any error in the answer fails it.
    async fn query<T: DeserializeOwned>(
        &self,
        query: &str,
        mut variables: Value,
    ) -> anyhow::Result<T> {
        variables["owner"] = json!(self.owner);
        variables["name"] = json!(self.name);
        self.graphql(query, variables).await?.all()
    }

    /// Runs one GraphQL query or mutation. Its answer may hold both data and errors.
    async fn graphql<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: Value,
    ) -> anyhow::Result<GraphqlReply<T>> {
        let url = Url::parse(API_URL)?.join("graphql")?;
        let body = json!({ "query": query, "variables": variables });
        self.send(Method::POST, url, &body).await?.json()
    }

    /// The address of something in the repository. Each part is a segment of its own, so no
    /// character of a label or a branch name leads elsewhere.
    fn url<'a>(&self, parts: impl IntoIterator<Item = &'a str>) -> Url {
        let mut url = Url::parse(API_URL).expect("the API's address is one");
        url.path_segments_mut()
            .expect("the API's address has a path")
            .extend(["repos", &self.owner, &self.name])
            .extend(parts);
        url
    }

    /// Sends `body` as JSON. On a 401 it reads the token again and retries once; any other
    /// answer but a success is an error.
    async fn send(&self, method: Method, url: Url, body: &Value) -> anyhow::Result<Reply> {
        let mut retried = false;
        loop {
            let token = self.token.lock().await.clone();
            let response = self
                .http
                .request(method.clone(), url.clone())
                .bearer_auth(&token)
                .header("accept", "application/vnd.github+json")
                .json(body)
                .send()
                .await
                .map_err(Failure::unreachable)?;
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED && !retried {
                retried = true;
                *self.token.lock().await = gh_token().await?;
                continue;
            }
            let headers = response.headers().clone();
            let body = response.bytes().await.map_err(Failure::unreachable)?;
            if !status.is_success() {
                let text = String::from_utf8_lossy(&body);
                return Err(anyhow::Error::new(refusal(status, &headers, &text)));
            }
            return Ok(Reply {
                status,
                body: body.to_vec(),
            });
        }
    }

    /// Changes PR `pr`.
    async fn patch_pr(&self, pr: u64, change: &Value) -> anyhow::Result<()> {
        let url = self.url(["pulls", &pr.to_string()]);
        self.send(Method::PATCH, url, change).await?;
        Ok(())
    }

    /// Everything from `first` on: its own nodes and those of the pages after it.
    async fn all<T: DeserializeOwned>(
        &self,
        first: Page<T>,
        connection: &str,
        branch: Option<&str>,
    ) -> anyhow::Result<Vec<T>> {
        let mut nodes = first.nodes;
        let mut next = first.page_info.next();
        let query = page_query(connection);
        while let Some(after) = next {
            let mut variables = json!({ "after": after });
            if let Some(branch) = branch {
                variables["branch"] = json!(branch);
            }
            let data: PageData<T> = self.query(&query, variables).await?;
            let page = data.repository.context("the repository is gone")?.page;
            nodes.extend(page.nodes);
            next = page.page_info.next();
        }
        Ok(nodes)
    }

    /// Fills in what the first query leaves open, with one more for all PRs together: how far each
    /// open one is [`PullRequest::behind`], what its `threads` begin with, and whether one that
    /// GitHub calls failed did fail. A PR GitHub cannot compare is left without an answer.
    async fn compare_with_base(
        &self,
        prs: &mut [PullRequest],
        mut threads: BTreeMap<u64, Vec<ReviewThread>>,
    ) -> anyhow::Result<()> {
        let heads: BTreeMap<u64, &str> = prs
            .iter()
            .filter(|pr| pr.state == PrState::Open)
            .map(|pr| (pr.number, pr.head_commit.as_str()))
            .collect();
        let red = red(prs);
        if heads.is_empty() && red.is_empty() {
            return Ok(());
        }
        let variables = json!({ "owner": self.owner, "name": self.name });
        let ids = threads.values().flatten().map(|thread| thread.id.as_str());
        let query = compare_query(&heads, &red, &ids.collect::<Vec<_>>());
        doubt_failures(prs);
        let reply: GraphqlReply<CompareData> = self.graphql(&query, variables).await?;
        if let Some(error) = reply.errors.first() {
            tracing::warn!("GitHub cannot compare every open PR: {}", error.message);
        }
        let Some(mut data) = reply.data else {
            return Ok(());
        };
        let checks = data.checks();
        let mut begin = data.threads();
        let behind = data.behind();
        for pr in prs {
            pr.ci = checks.get(&pr.number).copied().unwrap_or(pr.ci);
            if pr.state == PrState::Open {
                pr.behind = behind.get(&pr.number).copied();
                let threads = threads.remove(&pr.number).unwrap_or_default();
                add_threads(pr, threads, &mut begin);
            }
        }
        Ok(())
    }
}

/// A successful answer.
struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn json<T: DeserializeOwned>(&self) -> anyhow::Result<T> {
        serde_json::from_slice(&self.body).context("cannot read GitHub's answer")
    }
}

impl Github for GraphqlGithub {
    async fn snapshot(&self, branches: &[String]) -> anyhow::Result<Snapshot> {
        let at = now_unix();
        let mut variables = json!({});
        for (index, branch) in branches.iter().enumerate() {
            variables[format!("b{index}")] = json!(branch);
            variables[format!("r{index}")] = json!(format!("refs/heads/{branch}"));
        }
        let data: SnapshotData = self
            .query(&snapshot_query(branches.len()), variables)
            .await?;
        let node = data
            .repository
            .ok_or_else(|| anyhow!("{}/{} is not on GitHub", self.owner, self.name))?;

        let mut read = Pages {
            milestones: self.all(node.milestones, MILESTONES, None).await?,
            issues: self.all(node.issues, ISSUES, None).await?,
            prs: self.all(node.open, OPEN_PRS, None).await?,
            branches: BTreeMap::new(),
        };
        read.prs.extend(node.merged.nodes);
        let mut asked = data.branches;
        for (index, name) in branches.iter().enumerate() {
            let Some(branch) = asked.remove(&format!("b{index}")).flatten() else {
                continue;
            };
            let into = self.all(branch.into, INTO, Some(name)).await?;
            read.prs.extend(into);
            read.prs.extend(branch.out.nodes);
            if let Some(found) = branch.branch {
                read.branches.insert(name.clone(), found.into());
            }
        }

        let threads = read.threads();
        let mut snapshot = read.into_snapshot(node.repo.read()?, at);
        // Without the comparison no PR merges, but everything else goes on.
        if let Err(error) = self.compare_with_base(&mut snapshot.prs, threads).await {
            tracing::warn!("cannot compare the open PRs with their base branches: {error:#}");
        }
        Ok(snapshot)
    }

    async fn assign(&self, issue: u64, login: &str) -> anyhow::Result<()> {
        let url = self.url(["issues", &issue.to_string(), "assignees"]);
        let reply: AssignReply = self
            .send(Method::POST, url, &json!({ "assignees": [login] }))
            .await
            .with_context(|| format!("cannot assign #{issue} to {login}"))?
            .json()?;
        // GitHub silently ignores a login that cannot be assigned.
        if !reply
            .assignees
            .iter()
            .any(|actor| actor.login.eq_ignore_ascii_case(login))
        {
            bail!("GitHub did not assign #{issue} to {login}");
        }
        Ok(())
    }

    async fn unassign(&self, issue: u64, login: &str) -> anyhow::Result<()> {
        let url = self.url(["issues", &issue.to_string(), "assignees"]);
        self.send(Method::DELETE, url, &json!({ "assignees": [login] }))
            .await
            .with_context(|| format!("cannot unassign {login} from #{issue}"))?;
        Ok(())
    }

    async fn remove_label(&self, issue: u64, label: &str) -> anyhow::Result<()> {
        let url = self.url(["issues", &issue.to_string(), "labels", label]);
        match self.send(Method::DELETE, url, &json!({})).await {
            Err(error) if status_of(&error) == Some(StatusCode::NOT_FOUND) => Ok(()),
            result => result
                .map(|_| ())
                .with_context(|| format!("cannot remove the label {label:?} of #{issue}")),
        }
    }

    async fn add_label(&self, issue: u64, label: &str) -> anyhow::Result<()> {
        let url = self.url(["issues", &issue.to_string(), "labels"]);
        self.send(Method::POST, url, &json!({ "labels": [label] }))
            .await
            .with_context(|| format!("cannot add the label {label:?} to #{issue}"))?;
        Ok(())
    }

    async fn comment(&self, number: u64, body: &str) -> anyhow::Result<()> {
        let url = self.url(["issues", &number.to_string(), "comments"]);
        self.send(Method::POST, url, &json!({ "body": body }))
            .await
            .with_context(|| format!("cannot comment on #{number}"))?;
        Ok(())
    }

    async fn recent_comments(&self, number: u64) -> anyhow::Result<Vec<CommentText>> {
        let data: RecentCommentsData = self
            .query(RECENT_COMMENTS_QUERY, json!({ "number": number }))
            .await
            .with_context(|| format!("cannot read the comments on #{number}"))?;
        data.comments()
            .ok_or_else(|| anyhow!("#{number} not found in {}/{}", self.owner, self.name))
    }

    async fn labels(&self) -> anyhow::Result<Vec<String>> {
        let first = Page {
            page_info: PageInfo {
                has_next_page: true,
                end_cursor: None,
            },
            nodes: Vec::<Label>::new(),
        };
        let labels = self.all(first, LABELS, None).await?;
        Ok(labels.into_iter().map(|label| label.name).collect())
    }

    async fn create_label(&self, label: &NewLabel) -> anyhow::Result<()> {
        let body = json!({
            "name": label.name,
            "color": label.color,
            "description": label.description,
        });
        self.send(Method::POST, self.url(["labels"]), &body)
            .await
            .with_context(|| format!("cannot create the label {:?}", label.name))?;
        Ok(())
    }

    async fn create_branch(&self, name: &str, commit: &str) -> anyhow::Result<()> {
        let body = json!({ "ref": format!("refs/heads/{name}"), "sha": commit });
        self.send(Method::POST, self.url(["git", "refs"]), &body)
            .await
            .with_context(|| format!("cannot create the branch {name}"))?;
        Ok(())
    }

    async fn delete_branch(&self, name: &str) -> anyhow::Result<()> {
        // A slash in the name is one in the address too.
        let url = self.url(["git", "refs", "heads"].into_iter().chain(name.split('/')));
        match self.send(Method::DELETE, url, &json!({})).await {
            Err(error) if is_missing_ref(&error) => Ok(()),
            result => result
                .map(|_| ())
                .with_context(|| format!("cannot delete the branch {name}")),
        }
    }

    async fn merge_branch(&self, into: &str, from: &str) -> anyhow::Result<BranchMerge> {
        let body = json!({ "base": into, "head": from });
        match self.send(Method::POST, self.url(["merges"]), &body).await {
            Ok(reply) if reply.status == StatusCode::NO_CONTENT => Ok(BranchMerge::Nothing),
            Ok(_) => Ok(BranchMerge::Merged),
            Err(error) if status_of(&error) == Some(StatusCode::CONFLICT) => {
                Ok(BranchMerge::Conflict)
            }
            Err(error) => Err(error).with_context(|| format!("cannot merge {from} into {into}")),
        }
    }

    async fn create_pr(&self, pr: &NewPr) -> anyhow::Result<u64> {
        let mut body = json!({
            "head": pr.head,
            "base": pr.base,
            "title": pr.title,
            "body": pr.body,
            "draft": pr.draft,
        });
        let mut sent = self.send(Method::POST, self.url(["pulls"]), &body).await;
        if pr.draft && sent.as_ref().is_err_and(allows_no_drafts) {
            body["draft"] = json!(false);
            sent = self.send(Method::POST, self.url(["pulls"]), &body).await;
        }
        let created: CreatedPr = sent
            .with_context(|| format!("cannot open a PR for {}", pr.head))?
            .json()?;
        Ok(created.number)
    }

    async fn closed_pr(&self, head: &str) -> anyhow::Result<Option<u64>> {
        let data: ClosedPrData = self
            .query(CLOSED_PR_QUERY, json!({ "head": head }))
            .await
            .with_context(|| format!("cannot read the closed PRs of the branch {head}"))?;
        data.pr()
            .with_context(|| format!("{}/{} not found", self.owner, self.name))
    }

    async fn edit_pr_body(&self, pr: u64, body: &str) -> anyhow::Result<()> {
        self.patch_pr(pr, &json!({ "body": body }))
            .await
            .with_context(|| format!("cannot write the text of PR #{pr}"))
    }

    async fn edit_pr_title(&self, pr: u64, title: &str) -> anyhow::Result<()> {
        self.patch_pr(pr, &json!({ "title": title }))
            .await
            .with_context(|| format!("cannot write the title of PR #{pr}"))
    }

    async fn mark_ready(&self, pr: u64) -> anyhow::Result<()> {
        let doing = || format!("cannot mark PR #{pr} as ready");
        let number = json!({ "number": pr });
        let data: DraftData = self.query(DRAFT_QUERY, number).await.with_context(doing)?;
        let draft = data
            .repository
            .and_then(|repository| repository.pull_request)
            .with_context(|| format!("PR #{pr} not found in {}/{}", self.owner, self.name))?;
        if draft.is_draft {
            let reply: GraphqlReply<Value> = self
                .graphql(READY_MUTATION, json!({ "pr": draft.id }))
                .await
                .with_context(doing)?;
            reply.all().with_context(doing)?;
        }
        Ok(())
    }

    async fn close_pr(&self, pr: u64) -> anyhow::Result<()> {
        self.patch_pr(pr, &json!({ "state": "closed" }))
            .await
            .with_context(|| format!("cannot close PR #{pr}"))
    }

    async fn update_branch(&self, pr: u64, head: &str) -> anyhow::Result<()> {
        let url = self.url(["pulls", &pr.to_string(), "update-branch"]);
        self.send(Method::PUT, url, &json!({ "expected_head_sha": head }))
            .await
            .with_context(|| format!("cannot update the branch of PR #{pr}"))?;
        Ok(())
    }

    async fn retarget(&self, pr: u64, base: &str) -> anyhow::Result<()> {
        self.patch_pr(pr, &json!({ "base": base }))
            .await
            .with_context(|| format!("cannot retarget PR #{pr} to {base}"))
    }

    async fn pr_now(&self, pr: u64) -> anyhow::Result<PrNow> {
        let data: PrNowData = self
            .query(PR_NOW_QUERY, json!({ "number": pr }))
            .await
            .with_context(|| format!("cannot read PR #{pr}"))?;
        data.pr()
            .with_context(|| format!("PR #{pr} not found in {}/{}", self.owner, self.name))
    }

    async fn branch_methods(&self, branch: &str) -> anyhow::Result<Vec<MergeMethod>> {
        let name = json!({ "branch": format!("refs/heads/{branch}") });
        let data: RulesData = self
            .query(BRANCH_RULES_QUERY, name)
            .await
            .with_context(|| format!("cannot read the rules of the branch {branch}"))?;
        Ok(data.methods())
    }

    async fn merge(&self, pr: u64, head: &str, method: MergeMethod) -> anyhow::Result<()> {
        let url = self.url(["pulls", &pr.to_string(), "merge"]);
        let body = json!({ "sha": head, "merge_method": method.as_str() });
        let reply: MergeReply = self
            .send(Method::PUT, url, &body)
            .await
            .with_context(|| format!("cannot merge PR #{pr}"))?
            .json()?;
        if !reply.merged {
            bail!("GitHub did not merge PR #{pr}: {}", reply.message);
        }
        Ok(())
    }
}

/// GitHub answers so for a branch to delete that is not there.
fn is_missing_ref(error: &anyhow::Error) -> bool {
    match status_of(error) {
        Some(StatusCode::NOT_FOUND) => true,
        Some(StatusCode::UNPROCESSABLE_ENTITY) => {
            format!("{error:#}").contains("Reference does not exist")
        }
        _ => false,
    }
}

fn allows_no_drafts(error: &anyhow::Error) -> bool {
    status_of(error) == Some(StatusCode::UNPROCESSABLE_ENTITY)
        && format!("{error:#}").contains("Draft pull requests are not supported")
}

/// `2026-10-05T14:03:59Z` in Unix seconds. GitHub's times are always UTC.
fn unix(time: &str) -> Option<u64> {
    let number = |from: usize, to: usize| time.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !(1..=12).contains(&month) {
        return None;
    }
    // Years begin in March here, so the leap day is a year's last one.
    let (year, month) = match month {
        1 | 2 => (year - 1, month + 9),
        _ => (year, month - 3),
    };
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day - 1;
    // Days from 0000-03-01 to 1970-01-01.
    let since_1970 = days - 719_468;
    u64::try_from(((since_1970 * 24 + hour) * 60 + minute) * 60 + second).ok()
}

// The queries. The connections are templates: AFTER becomes the cursor of a later page and BRANCH
// the variable with the branch's name. GitHub counts a query's cost by the connections below a
// connection, times its page size: issues are the expensive ones.

const MILESTONES: &str = "milestones(first: 50, states: OPENAFTER) {
  pageInfo { hasNextPage endCursor }
  nodes {
    number title url description dueOn
    open: issues(states: OPEN) { totalCount }
    closed: issues(states: CLOSED) { totalCount }
  }
}";

/// Issue dependencies are GitHub's native ones, also with issues of other repositories. The other
/// side of `blockedBy` comes out of the issues themselves, because all open ones are here. PRs
/// under issues would cost most and miss those that merge into a round.
const ISSUES: &str =
    "issues(first: 100, states: OPEN, orderBy: {field: CREATED_AT, direction: ASC}AFTER) {
  pageInfo { hasNextPage endCursor }
  nodes {
    number title url body
    author { login }
    milestone { title }
    assignees(first: 10) { nodes { login } }
    labels(first: 50) { nodes { name } }
    comments(last: 100) { totalCount nodes { author { login } } }
    blockedBy(first: 50) { nodes { number state repository { nameWithOwner } } }
  }
}";

/// What is not here comes with [`compare_query`]: a thread's first comment, because below every
/// thread of every PR it would cost 50 points. A review is also what GitHub makes of comments on
/// lines and of an answer in a thread.
const OPEN_PRS: &str = "pullRequests(first: 50, states: OPENAFTER) {
  pageInfo { hasNextPage endCursor }
  nodes {
    ...pr
    closingIssuesReferences(first: 20) { nodes { number repository { nameWithOwner } } }
    mergeStateStatus
    labels(first: 20) { nodes { name } }
    comments(last: 100) { nodes { author { login } body url } }
    reviews(last: 100, states: [COMMENTED, CHANGES_REQUESTED, APPROVED]) {
      nodes { state author { login } body url }
    }
  }
}";

/// GitHub cannot sort by the time of the merge. A merge is an update, so a PR that just merged
/// is among the first.
const MERGED_PRS: &str = "pullRequests(first: 50, states: MERGED, \
 orderBy: {field: UPDATED_AT, direction: DESC}) {
  nodes {
    ...pr
    closingIssuesReferences(first: 20) { nodes { number repository { nameWithOwner } } }
  }
}";

/// The PRs that merged into a branch. Only a round's: the default branch has all there ever were.
const INTO: &str = "pullRequests(first: 50, states: MERGED, baseRefName: BRANCHAFTER) {
  pageInfo { hasNextPage endCursor }
  nodes { ...pr }
}";

const LABELS: &str =
    "labels(first: 100AFTER) { pageInfo { hasNextPage endCursor } nodes { name } }";

/// The checks one by one take GitHub so long in a repository with many of them that it gives up
/// (it answers within 10 seconds or not at all), so [`compare_query`] asks for those that count.
const PR_FRAGMENT: &str = "
fragment pr on PullRequest {
  number title url body state isDraft isCrossRepository
  headRefName headRefOid baseRefName mergedAt additions deletions changedFiles
  mergeCommit { oid }
  author { login }
  reviewThreads(first: 100) { nodes { id isResolved path } }
  statusCheckRollup { state }
}";

const CHECKS: &str = "statusCheckRollup {
  state
  contexts(first: 100) {
    totalCount
    nodes {
      ... on CheckRun {
        status conclusion checkSuite { workflowRun { runNumber event workflow { id } } }
      }
      ... on StatusContext { state }
    }
  }
}";

/// The one query of a snapshot, for `branches` asked branches. A branch that does not exist has
/// no `ref`, and comparing it from there is no error. `HEAD` is the default branch, which is not
/// to be among them: its head is here anyway, and all that ever merged into it takes many pages.
fn snapshot_query(branches: usize) -> String {
    let first = |connection: &str| connection.replace("AFTER", "");
    let mut query = String::from("query($owner: String!, $name: String!");
    for index in 0..branches {
        let _ = write!(query, ", $b{index}: String!, $r{index}: String!");
    }
    let _ = write!(
        query,
        ") {{
repository(owner: $owner, name: $name) {{
nameWithOwner isArchived viewerPermission
mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed
defaultBranchRef {{ name target {{ oid }} }}
{}
{}
open: {}
merged: {MERGED_PRS}
}}",
        first(MILESTONES),
        first(ISSUES),
        first(OPEN_PRS),
    );
    for index in 0..branches {
        let into = first(INTO).replace("BRANCH", &format!("$b{index}"));
        let _ = write!(
            query,
            "
b{index}: repository(owner: $owner, name: $name) {{
branch: ref(qualifiedName: $r{index}) {{
  target {{ oid }}
  compare(headRef: \"HEAD\") {{ aheadBy behindBy }}
}}
into: {into}
out: pullRequests(last: 1, states: MERGED, headRefName: $b{index}) {{ nodes {{ ...pr }} }}
}}"
        );
    }
    query.push_str("\n}");
    query.push_str(PR_FRAGMENT);
    query
}

/// The query for a later page of `connection`. GitHub refuses a variable or a fragment that is
/// not used.
fn page_query(connection: &str) -> String {
    let mut query = String::from("query($owner: String!, $name: String!, $after: String");
    if connection.contains("BRANCH") {
        query.push_str(", $branch: String!");
    }
    let page = connection
        .replace("AFTER", ", after: $after")
        .replace("BRANCH", "$branch");
    let _ = write!(
        query,
        ") {{ repository(owner: $owner, name: $name) {{ page: {page} }} }}"
    );
    if connection.contains("...pr") {
        query.push_str(PR_FRAGMENT);
    }
    query
}

/// One query for all open PRs: how far each PR's base branch and its head are apart. With it come
/// the checks of the `red` PRs one by one, and what the threads with these ids begin with. The
/// numbers, shas and ids come from GitHub itself, so they are safe to write into the query.
fn compare_query(heads: &BTreeMap<u64, &str>, red: &[u64], threads: &[&str]) -> String {
    let mut query = String::from(
        "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) {",
    );
    for (number, head) in heads {
        let _ = write!(
            query,
            " pr{number}: pullRequest(number: {number}) \
             {{ number baseRef {{ compare(headRef: \"{head}\") {{ aheadBy behindBy }} }} }}"
        );
    }
    for number in red {
        let _ = write!(
            query,
            " red{number}: pullRequest(number: {number}) {{ number {CHECKS} }}"
        );
    }
    query.push_str(" }");
    // GitHub takes no more ids at once.
    for (index, ids) in threads.chunks(100).enumerate() {
        let _ = write!(
            query,
            " t{index}: nodes(ids: {ids:?}) {{ ... on PullRequestReviewThread \
             {{ id comments(first: 1) {{ nodes {{ author {{ login }} body url }} }} }} }}"
        );
    }
    query.push_str(" }");
    query
}

const RECENT_COMMENTS_QUERY: &str = "
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issueOrPullRequest(number: $number) {
      ... on Issue { comments(last: 20) { nodes { author { login } body } } }
      ... on PullRequest { comments(last: 20) { nodes { author { login } body } } }
    }
  }
}";

const DRAFT_QUERY: &str = "
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) { pullRequest(number: $number) { id isDraft } }
}";

const CLOSED_PR_QUERY: &str = "
query($owner: String!, $name: String!, $head: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(last: 20, states: CLOSED, headRefName: $head) {
      nodes { number isCrossRepository }
    }
  }
}";

const PR_NOW_QUERY: &str = "
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      state baseRefName headRefOid
      commits(last: 1) { nodes { commit { oid parents(first: 3) { nodes { oid } } } } }
    }
  }
}";

/// The rules of both kinds: `refUpdateRule` is the older branch protection, `rules` are the
/// rulesets.
const BRANCH_RULES_QUERY: &str = "
query($owner: String!, $name: String!, $branch: String!) {
  repository(owner: $owner, name: $name) {
    ref(qualifiedName: $branch) {
      refUpdateRule { requiresLinearHistory }
      rules(first: 100) {
        nodes { type parameters { ... on PullRequestParameters { allowedMergeMethods } } }
      }
    }
  }
}";

const READY_MUTATION: &str = "
mutation($pr: ID!) {
  markPullRequestReadyForReview(input: {pullRequestId: $pr}) { pullRequest { isDraft } }
}";

// GitHub's answers.

#[derive(Deserialize)]
struct GraphqlReply<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphqlError>,
}

impl<T> GraphqlReply<T> {
    /// The data, when nothing went wrong.
    fn all(self) -> anyhow::Result<T> {
        if let Some(error) = self.errors.into_iter().next() {
            return Err(anyhow::Error::new(Failure::from(error)));
        }
        self.data.context("GitHub returned no data")
    }
}

#[derive(Deserialize)]
struct GraphqlError {
    message: String,
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl From<GraphqlError> for Failure {
    fn from(error: GraphqlError) -> Self {
        // GraphQL answers 200 for these two, too.
        let offline = matches!(error.kind.as_deref(), Some("RATE_LIMITED" | "RATE_LIMIT"))
            || error.message.starts_with("Something went wrong");
        Self {
            message: format!("GitHub GraphQL error: {}", error.message),
            status: None,
            offline,
        }
    }
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

// By hand: the derived one asks for `T: Default`.
impl<T> Default for Nodes<T> {
    fn default() -> Self {
        Self { nodes: Vec::new() }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    page_info: PageInfo,
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

impl PageInfo {
    /// The cursor to go on from; the inner `None` is the beginning.
    fn next(self) -> Option<Option<String>> {
        self.has_next_page.then_some(self.end_cursor)
    }
}

#[derive(Deserialize)]
struct PageData<T> {
    repository: Option<PageRepository<T>>,
}

#[derive(Deserialize)]
struct PageRepository<T> {
    page: Page<T>,
}

#[derive(Deserialize)]
struct SnapshotData {
    repository: Option<RepositoryNode>,
    /// `b0`, `b1` and so on, in the order the branches were asked for.
    #[serde(flatten)]
    branches: HashMap<String, Option<AskedBranch>>,
}

#[derive(Deserialize)]
struct RepositoryNode {
    #[serde(flatten)]
    repo: RepoNode,
    milestones: Page<MilestoneNode>,
    issues: Page<IssueNode>,
    open: Page<PullRequestNode>,
    merged: Nodes<PullRequestNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoNode {
    name_with_owner: String,
    is_archived: bool,
    viewer_permission: Option<String>,
    merge_commit_allowed: bool,
    squash_merge_allowed: bool,
    rebase_merge_allowed: bool,
    default_branch_ref: Option<RefName>,
}

#[derive(Deserialize)]
struct RefName {
    name: String,
    target: Target,
}

impl RepoNode {
    fn read(self) -> anyhow::Result<Repo> {
        let default = self
            .default_branch_ref
            .with_context(|| format!("{} has no commits yet", self.name_with_owner))?;
        let methods = [
            (self.merge_commit_allowed, MergeMethod::Merge),
            (self.squash_merge_allowed, MergeMethod::Squash),
            (self.rebase_merge_allowed, MergeMethod::Rebase),
        ];
        let may = ["ADMIN", "MAINTAIN", "WRITE"];
        Ok(Repo {
            default_branch: default.name,
            default_head: default.target.oid,
            can_push: !self.is_archived
                && self
                    .viewer_permission
                    .is_some_and(|permission| may.contains(&permission.as_str())),
            methods: methods
                .into_iter()
                .filter_map(|(allowed, method)| allowed.then_some(method))
                .collect(),
            name: self.name_with_owner,
        })
    }
}

#[derive(Deserialize)]
struct AskedBranch {
    branch: Option<RefNode>,
    into: Page<PullRequestNode>,
    out: Nodes<PullRequestNode>,
}

#[derive(Deserialize)]
struct RefNode {
    target: Target,
    /// The default branch as the branch sees it: ahead by what the branch lacks.
    compare: Option<Comparison>,
}

#[derive(Deserialize)]
struct Target {
    oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comparison {
    ahead_by: u32,
    behind_by: u32,
}

impl From<RefNode> for Branch {
    fn from(node: RefNode) -> Self {
        Self {
            head: node.target.oid,
            behind: node.compare.as_ref().map_or(0, |compare| compare.ahead_by),
            ahead: node.compare.map_or(0, |compare| compare.behind_by),
        }
    }
}

/// All pages of a snapshot.
struct Pages {
    milestones: Vec<MilestoneNode>,
    issues: Vec<IssueNode>,
    /// The open ones first, which have the most fields. A PR may be in here several times.
    prs: Vec<PullRequestNode>,
    branches: BTreeMap<String, Branch>,
}

impl Pages {
    /// The threads of the open PRs, by the PR's number. One from a fork belongs to no issue, so
    /// nobody asks what is said on it.
    fn threads(&self) -> BTreeMap<u64, Vec<ReviewThread>> {
        let own = |pr: &&PullRequestNode| pr.state == "OPEN" && !pr.is_cross_repository;
        let open = self.prs.iter().filter(own);
        open.map(|pr| (pr.number, pr.review_threads.nodes.clone()))
            .collect()
    }

    fn into_snapshot(self, repo: Repo, at: u64) -> Snapshot {
        let mut milestones: Vec<Milestone> = self.milestones.into_iter().map(Into::into).collect();
        milestones.sort_by_key(|milestone| {
            let due = milestone.due;
            (due.is_none(), due, milestone.number)
        });
        // Sorted by number, and each once.
        let mut issues: BTreeMap<u64, Issue> = BTreeMap::new();
        for node in self.issues {
            issues.insert(node.number, node.into_issue(&repo));
        }
        let mut blocking: BTreeMap<u64, Vec<Relation>> = BTreeMap::new();
        for issue in issues.values() {
            for blocker in &issue.blocked_by {
                blocking.entry(blocker.number).or_default().push(Relation {
                    number: issue.number,
                    open: true,
                });
            }
        }
        for (number, blocked) in blocking {
            if let Some(issue) = issues.get_mut(&number) {
                issue.blocking = blocked;
            }
        }
        let mut prs: BTreeMap<u64, PullRequest> = BTreeMap::new();
        for node in self.prs {
            prs.entry(node.number)
                .or_insert_with(|| node.into_pr(&repo.name));
        }
        Snapshot {
            repo,
            milestones,
            issues: issues.into_values().collect(),
            prs: prs.into_values().collect(),
            branches: self.branches,
            at,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MilestoneNode {
    number: u64,
    title: String,
    url: String,
    description: Option<String>,
    due_on: Option<String>,
    open: Count,
    closed: Count,
}

impl From<MilestoneNode> for Milestone {
    fn from(node: MilestoneNode) -> Self {
        Self {
            number: node.number,
            title: node.title,
            url: node.url,
            description: node.description.unwrap_or_default(),
            open_issues: node.open.total_count,
            closed_issues: node.closed.total_count,
            due: node.due_on.as_deref().and_then(unix),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: u32,
}

#[derive(Deserialize)]
struct Actor {
    login: String,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

#[derive(Deserialize)]
struct Titled {
    title: String,
}

#[derive(Deserialize)]
struct Comment {
    author: Option<Actor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comments {
    total_count: u32,
    nodes: Vec<Comment>,
}

/// The author's login. GitHub shows a deleted account as `ghost`.
fn login(author: Option<&Actor>) -> String {
    author.map_or("ghost", |actor| &actor.login).to_owned()
}

fn names(labels: Option<Nodes<Label>>) -> Vec<String> {
    let labels = labels.unwrap_or_default().nodes;
    labels.into_iter().map(|label| label.name).collect()
}

#[derive(Deserialize)]
struct RelationNode {
    number: u64,
    state: String,
    repository: RepositoryName,
}

impl From<RelationNode> for Relation {
    fn from(node: RelationNode) -> Self {
        Self {
            number: node.number,
            open: node.state == "OPEN",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueNode {
    number: u64,
    title: String,
    url: String,
    body: String,
    author: Option<Actor>,
    milestone: Option<Titled>,
    assignees: Nodes<Actor>,
    labels: Option<Nodes<Label>>,
    comments: Comments,
    blocked_by: Nodes<RelationNode>,
}

impl IssueNode {
    fn into_issue(self, repo: &Repo) -> Issue {
        // An issue elsewhere may have the number of one that is here.
        let blockers = self.blocked_by.nodes.into_iter();
        let (blocked_by, elsewhere): (Vec<_>, Vec<_>) =
            blockers.partition(|on| on.repository.name_with_owner == repo.name);
        let elsewhere = elsewhere.into_iter().filter(|on| on.state == "OPEN");
        Issue {
            number: self.number,
            title: self.title,
            url: self.url,
            body: self.body,
            open: true,
            milestone: self.milestone.map(|milestone| milestone.title),
            author: self.author.map(|actor| actor.login),
            assignees: self.assignees.nodes.into_iter().map(|a| a.login).collect(),
            labels: names(self.labels),
            comment_authors: self
                .comments
                .nodes
                .iter()
                .map(|comment| login(comment.author.as_ref()))
                .collect(),
            comment_count: self.comments.total_count,
            blocked_by: blocked_by.into_iter().map(Into::into).collect(),
            blocked_elsewhere: elsewhere
                .map(|on| format!("{}#{}", on.repository.name_with_owner, on.number))
                .collect(),
            blocking: Vec::new(),
            pull_requests: Vec::new(),
            target: repo.default_branch.clone(),
            landed: false,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestNode {
    number: u64,
    title: String,
    url: String,
    body: String,
    state: String,
    is_draft: bool,
    is_cross_repository: bool,
    head_ref_name: String,
    head_ref_oid: String,
    base_ref_name: String,
    merged_at: Option<String>,
    merge_commit: Option<Oid>,
    additions: u32,
    deletions: u32,
    changed_files: u32,
    author: Option<Actor>,
    closing_issues_references: Option<Nodes<IssueName>>,
    review_threads: Nodes<ReviewThread>,
    /// Of the head commit.
    status_check_rollup: Option<ChecksSum>,
    // Read for open PRs only.
    merge_state_status: Option<String>,
    labels: Option<Nodes<Label>>,
    comments: Option<Nodes<SaidNode>>,
    reviews: Option<Nodes<SaidNode>>,
}

#[derive(Deserialize)]
struct IssueName {
    number: u64,
    repository: RepositoryName,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryName {
    name_with_owner: String,
}

#[derive(Deserialize)]
struct ChecksSum {
    state: String,
}

/// The PRs whose checks GitHub sums up as failed. That sum also counts what a newer run replaced
/// (see [`checks`]); one that is green or still runs has nothing of the kind in it.
fn red(prs: &[PullRequest]) -> Vec<u64> {
    let red = prs.iter().filter(|pr| pr.ci == CiStatus::Failure);
    red.map(|pr| pr.number).collect()
}

/// Until its checks are known one by one, no open PR has failed: a session would start to fix it.
fn doubt_failures(prs: &mut [PullRequest]) {
    for pr in prs {
        if pr.state == PrState::Open && pr.ci == CiStatus::Failure {
            pr.ci = CiStatus::Pending;
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThread {
    id: String,
    is_resolved: bool,
    path: String,
}

/// A review, or a comment on a PR or in one of its threads.
#[derive(Deserialize)]
struct SaidNode {
    author: Option<Actor>,
    body: String,
    url: String,
    /// Of a review.
    state: Option<String>,
}

impl SaidNode {
    /// An approval without a word says nothing the owner has to read. Any other review does: one
    /// without a text of its own has comments on lines, or an answer in a thread.
    fn is_bare_approval(&self) -> bool {
        self.state.as_deref() == Some("APPROVED") && self.body.trim().is_empty()
    }

    fn about(self, path: Option<String>) -> Remark {
        Remark {
            path,
            author: login(self.author.as_ref()),
            text: beginning(&self.body),
            url: self.url,
        }
    }
}

/// How many of a PR's unresolved threads are read with their text.
const MOST_FINDINGS: usize = 20;

/// Puts the threads of `pr` in front of its findings, as far as nobody resolved them, and those
/// who began any of them among its reviewers. `begin`: the first comments, by the thread's id.
fn add_threads(
    pr: &mut PullRequest,
    threads: Vec<ReviewThread>,
    begin: &mut HashMap<String, SaidNode>,
) {
    let mut open = Vec::new();
    for thread in threads {
        // One without a comment is gone since.
        let Some(first) = begin.remove(&thread.id) else {
            continue;
        };
        let remark = first.about(Some(thread.path));
        pr.reviewers.push(remark.author.clone());
        if !thread.is_resolved && open.len() < MOST_FINDINGS {
            open.push(remark);
        }
    }
    open.append(&mut pr.findings);
    pr.findings = open;
}

impl PullRequestNode {
    /// `repo` is the repository's name as GitHub spells it. A PR can close issues of others
    /// too; those are not ours to look at.
    fn into_pr(self, repo: &str) -> PullRequest {
        let threads = self.review_threads.nodes;
        let resolved = threads.iter().filter(|thread| thread.is_resolved).count();
        let unresolved = threads.len() - resolved;
        let comments = self.comments.unwrap_or_default().nodes;
        let mut reviews = self.reviews.unwrap_or_default().nodes;
        reviews.retain(|review| !review.is_bare_approval());
        let authors = |said: &[SaidNode]| -> Vec<String> {
            said.iter().map(|one| login(one.author.as_ref())).collect()
        };
        let (reviewers, comment_authors) = (authors(&reviews), authors(&comments));
        let said = reviews.into_iter().chain(comments);
        let findings = said.map(|one| one.about(None));
        let closes = self.closing_issues_references.unwrap_or_default().nodes;
        PullRequest {
            number: self.number,
            url: self.url,
            title: self.title,
            body: self.body,
            author: self.author.map(|actor| actor.login),
            state: match self.state.as_str() {
                "MERGED" => PrState::Merged,
                "CLOSED" => PrState::Closed,
                _ => PrState::Open,
            },
            draft: self.is_draft,
            from_fork: self.is_cross_repository,
            head_branch: self.head_ref_name,
            head_commit: self.head_ref_oid,
            base_branch: self.base_ref_name,
            closes: closes
                .into_iter()
                .filter(|issue| issue.repository.name_with_owner == repo)
                .map(|issue| issue.number)
                .collect(),
            additions: self.additions,
            deletions: self.deletions,
            changed_files: self.changed_files,
            merged_at: self.merged_at.as_deref().and_then(unix),
            merge_commit: self.merge_commit.map(|commit| commit.oid),
            labels: names(self.labels),
            ci: self
                .status_check_rollup
                .map_or(CiStatus::None, |sum| checks::summed(&sum.state)),
            resolved_threads: u32::try_from(resolved).unwrap_or(u32::MAX),
            unresolved_threads: u32::try_from(unresolved).unwrap_or(u32::MAX),
            findings: findings.filter(|said| !said.text.is_empty()).collect(),
            reviewers,
            comment_authors,
            merge_state: match self.merge_state_status.as_deref() {
                Some("CLEAN") => MergeState::Clean,
                Some("BEHIND") => MergeState::Behind,
                Some("BLOCKED") => MergeState::Blocked,
                Some("DIRTY") => MergeState::Dirty,
                Some("DRAFT") => MergeState::Draft,
                Some("HAS_HOOKS") => MergeState::HasHooks,
                Some("UNSTABLE") => MergeState::Unstable,
                _ => MergeState::Unknown,
            },
            behind: None,
        }
    }
}

#[derive(Deserialize)]
struct CompareData {
    repository: Option<HashMap<String, Option<CompareNode>>>,
    /// `t0`, `t1` and so on: the threads that were asked for, without those that are gone.
    #[serde(flatten)]
    threads: HashMap<String, Option<Vec<Option<ThreadNode>>>>,
}

#[derive(Deserialize)]
struct ThreadNode {
    id: String,
    comments: Nodes<SaidNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompareNode {
    number: u64,
    base_ref: Option<BaseRef>,
    /// Of a red PR.
    status_check_rollup: Option<checks::Rollup>,
}

#[derive(Deserialize)]
struct BaseRef {
    compare: Option<Comparison>,
}

impl CompareData {
    /// What the checks of the red PRs really say, by PR number.
    fn checks(&self) -> HashMap<u64, CiStatus> {
        let prs = self.repository.iter().flat_map(HashMap::values).flatten();
        prs.filter_map(|pr| Some((pr.number, pr.status_check_rollup.as_ref()?.status())))
            .collect()
    }

    /// Takes the first comments of the threads out, by the thread's id.
    fn threads(&mut self) -> HashMap<String, SaidNode> {
        let threads = mem::take(&mut self.threads).into_values().flatten();
        let threads = threads.flatten().flatten();
        threads
            .filter_map(|thread| Some((thread.id, thread.comments.nodes.into_iter().next()?)))
            .collect()
    }

    /// Commits behind the base, by PR number. A PR whose base branch is gone is left out,
    /// and so is one that is not ahead: an open PR always is, but GitHub answers 0 and 0 for
    /// a head it does not know.
    fn behind(self) -> HashMap<u64, u32> {
        self.repository
            .into_iter()
            .flat_map(HashMap::into_values)
            .flatten()
            .filter_map(|node| {
                let compare = node.base_ref?.compare?;
                (compare.ahead_by > 0).then_some((node.number, compare.behind_by))
            })
            .collect()
    }
}

#[derive(Deserialize)]
struct RecentCommentsData {
    repository: Option<RecentCommentsRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecentCommentsRepository {
    issue_or_pull_request: Option<Commented>,
}

#[derive(Deserialize)]
struct Commented {
    comments: Nodes<CommentNode>,
}

#[derive(Deserialize)]
struct CommentNode {
    author: Option<Actor>,
    body: String,
}

impl RecentCommentsData {
    fn comments(self) -> Option<Vec<CommentText>> {
        let nodes = self.repository?.issue_or_pull_request?.comments.nodes;
        let text = |node: CommentNode| CommentText {
            author: node.author.map(|actor| actor.login),
            body: node.body,
        };
        Some(nodes.into_iter().map(text).collect())
    }
}

#[derive(Deserialize)]
struct DraftData {
    repository: Option<DraftRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DraftRepository {
    pull_request: Option<Draft>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Draft {
    id: String,
    is_draft: bool,
}

#[derive(Deserialize)]
struct ClosedPrData {
    repository: Option<ClosedPrRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosedPrRepository {
    pull_requests: Nodes<ClosedPrNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosedPrNode {
    number: u64,
    is_cross_repository: bool,
}

impl ClosedPrData {
    /// `None` when there is no such repository. A fork's branch of the same name is another one.
    fn pr(self) -> Option<Option<u64>> {
        let prs = self.repository?.pull_requests.nodes;
        let own = prs.iter().rfind(|pr| !pr.is_cross_repository);
        Some(own.map(|pr| pr.number))
    }
}

#[derive(Deserialize)]
struct PrNowData {
    repository: Option<PrNowRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrNowRepository {
    pull_request: Option<PrNowNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrNowNode {
    state: String,
    base_ref_name: String,
    head_ref_oid: String,
    commits: Nodes<MadeCommitNode>,
}

#[derive(Deserialize)]
struct MadeCommitNode {
    commit: MadeCommit,
}

#[derive(Deserialize)]
struct MadeCommit {
    oid: String,
    parents: Nodes<Oid>,
}

#[derive(Deserialize)]
struct Oid {
    oid: String,
}

impl PrNowData {
    fn pr(self) -> Option<PrNow> {
        let node = self.repository?.pull_request?;
        let mut commits = node.commits.nodes.into_iter().map(|node| node.commit);
        let head = commits.find(|commit| commit.oid == node.head_ref_oid);
        let parents = head.map(|head| head.parents.nodes).unwrap_or_default();
        Some(PrNow {
            state: match node.state.as_str() {
                "OPEN" => PrState::Open,
                "MERGED" => PrState::Merged,
                _ => PrState::Closed,
            },
            base_branch: node.base_ref_name,
            head_commit: node.head_ref_oid,
            head_parents: parents.into_iter().map(|parent| parent.oid).collect(),
        })
    }
}

#[derive(Deserialize)]
struct RulesData {
    repository: Option<RulesRepository>,
}

#[derive(Deserialize)]
struct RulesRepository {
    #[serde(rename = "ref")]
    branch: Option<RuledBranch>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuledBranch {
    ref_update_rule: Option<UpdateRule>,
    #[serde(default)]
    rules: Option<Nodes<RuleNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateRule {
    requires_linear_history: bool,
}

#[derive(Deserialize)]
struct RuleNode {
    #[serde(rename = "type")]
    kind: String,
    parameters: Option<RuleParameters>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuleParameters {
    allowed_merge_methods: Option<Vec<String>>,
}

impl RulesData {
    /// What every rule of the branch lets through.
    fn methods(self) -> Vec<MergeMethod> {
        let mut methods = vec![MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase];
        let Some(branch) = self.repository.and_then(|repository| repository.branch) else {
            return methods;
        };
        let mut linear = branch
            .ref_update_rule
            .is_some_and(|rule| rule.requires_linear_history);
        for rule in branch.rules.unwrap_or_default().nodes {
            linear |= rule.kind == "REQUIRED_LINEAR_HISTORY";
            let allowed = rule.parameters.and_then(|on| on.allowed_merge_methods);
            if let Some(allowed) = allowed {
                let is = |name: &String, method: &MergeMethod| {
                    name.eq_ignore_ascii_case(method.as_str())
                };
                methods.retain(|method| allowed.iter().any(|name| is(name, method)));
            }
        }
        if linear {
            methods.retain(|method| *method != MergeMethod::Merge);
        }
        methods
    }
}

#[derive(Deserialize)]
struct AssignReply {
    #[serde(default)]
    assignees: Vec<Actor>,
}

#[derive(Deserialize)]
struct CreatedPr {
    number: u64,
}

#[derive(Deserialize)]
struct MergeReply {
    merged: bool,
    #[serde(default)]
    message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data<T: DeserializeOwned>(json: &str) -> T {
        let reply: GraphqlReply<T> = serde_json::from_str(json).unwrap();
        reply.all().unwrap()
    }

    /// A reply to [`snapshot_query`] for two asked branches, as GitHub gave it, with other
    /// names and most of the nodes left out. `b1` does not exist. What people say on #1106 and
    /// the blockers in another repository are made up in the same shape.
    const SNAPSHOT: &str = include_str!("../tests/fixtures/github/snapshot.json");

    fn recorded() -> Snapshot {
        let data: SnapshotData = data(SNAPSHOT);
        let node = data.repository.unwrap();
        let mut branches = data.branches;
        let round = branches.remove("b0").unwrap().unwrap();
        let gone = branches.remove("b1").unwrap().unwrap();
        assert!(gone.branch.is_none() && gone.into.nodes.is_empty());
        let mut prs = node.open.nodes;
        prs.extend(node.merged.nodes);
        prs.extend(round.into.nodes);
        prs.extend(round.out.nodes);
        let pages = Pages {
            milestones: node.milestones.nodes,
            issues: node.issues.nodes,
            prs,
            branches: BTreeMap::from([(
                "milestone/m2-tools".to_owned(),
                round.branch.unwrap().into(),
            )]),
        };
        pages.into_snapshot(node.repo.read().unwrap(), 7)
    }

    #[test]
    fn a_recorded_reply_gives_the_repository_and_its_milestones() {
        let read = recorded();
        assert_eq!(
            read.repo,
            Repo {
                name: "o/r".to_owned(),
                default_branch: "main".to_owned(),
                default_head: "6f1c0d3b5a79e8421c2d4e6f80918273a4b5c6d7".to_owned(),
                can_push: true,
                methods: vec![MergeMethod::Merge, MergeMethod::Rebase],
            }
        );
        // The one with a due date comes first.
        let milestones: Vec<_> = read
            .milestones
            .iter()
            .map(|m| (m.number, m.title.as_str(), m.open_issues, m.closed_issues))
            .collect();
        assert_eq!(
            milestones,
            [
                (57, "M57: Sound", 9, 0),
                (54, "M54: UI for tools", 1, 10),
                (56, "M56: Movement", 8, 0)
            ]
        );
        assert_eq!(read.milestones[0].due, Some(1_798_934_400));
        assert_eq!(read.milestones[0].description, "**Waits for:** M56");
        assert_eq!(read.milestones[1].description, "", "it has none");
        assert_eq!(
            read.branches["milestone/m2-tools"],
            Branch {
                head: "852538e6c1d75505ba07da7693d3bd69cab3eb0b".to_owned(),
                behind: 3,
                ahead: 21,
            }
        );
    }

    #[test]
    fn a_recorded_reply_gives_the_open_issues() {
        let read = recorded();
        let numbers: Vec<u64> = read.issues.iter().map(|issue| issue.number).collect();
        assert_eq!(numbers, [470, 1010, 1011]);

        let issue = read.issue(1011).unwrap();
        assert!(issue.open && !issue.landed);
        assert_eq!(issue.title, "UI5: Scroll containers");
        assert_eq!(issue.milestone.as_deref(), Some("M54: UI for tools"));
        assert_eq!(issue.author.as_deref(), Some("owner"));
        assert_eq!(issue.assignees, ["owner"]);
        assert!(issue.has_label("Area/UI"));
        assert_eq!(issue.comment_authors, ["owner", "ghost"]);
        assert_eq!(issue.comment_count, 102);
        assert!(issue.body.starts_with("Branch `feat/ui-scroll`"));
        assert_eq!(issue.target, "main");
        let relation = |number, open| Relation { number, open };
        assert_eq!(
            issue.blocked_by,
            [relation(1009, false), relation(1010, true)]
        );
        // The other side comes from the issues themselves.
        assert_eq!(read.issue(1010).unwrap().blocking, [relation(1011, true)]);

        let loose = read.issue(470).unwrap();
        assert_eq!((loose.milestone.as_ref(), &loose.author), (None, &None));
    }

    #[test]
    fn a_blocker_in_another_repository_is_not_the_issue_here_with_its_number() {
        let read = recorded();
        // #470 and #1011 are here too. Only #470 there is open.
        let blocked = read.issue(1010).unwrap();
        let here = Relation {
            number: 1009,
            open: false,
        };
        assert_eq!(blocked.blocked_by, [here]);
        assert_eq!(blocked.blocked_elsewhere, ["o/other#470"]);
        assert_eq!(read.issue(470).unwrap().blocking, []);
        assert_eq!(read.issue(1011).unwrap().blocking, []);
    }

    #[test]
    fn a_recorded_reply_gives_each_pr_once() {
        let read = recorded();
        let numbers: Vec<u64> = read.prs.iter().map(|pr| pr.number).collect();
        assert_eq!(numbers, [995, 1042, 1064, 1105, 1106, 1107]);

        let open = read.pr(1106).unwrap();
        assert_eq!(open.state, PrState::Open);
        assert_eq!(open.head_branch, "feat/ui-scroll");
        assert_eq!(open.base_branch, "main");
        assert_eq!(open.closes, [1011], "not the one of another repository");
        assert_eq!(open.ci, CiStatus::Failure);
        assert_eq!((open.resolved_threads, open.unresolved_threads), (1, 1));
        assert_eq!(open.merge_state, MergeState::Behind);
        assert_eq!(open.labels, ["needs-design"]);
        assert_eq!(open.comment_authors, ["owner", "alice"]);
        assert_eq!((open.additions, open.deletions), (120, 14));
        assert_eq!(open.changed_files, 9);
        assert!(!open.from_fork && read.pr(1107).unwrap().from_fork);

        let merged = read.pr(1064).unwrap();
        assert_eq!(merged.state, PrState::Merged);
        assert_eq!(merged.merged_at, Some(1_796_490_239));
        let commit = merged.merge_commit.as_deref();
        assert_eq!(commit, Some("5e6f7a8b9c0d1e2f3a4b5c6d7e8f90123456789a"));
        // GitHub links no PR that merges into another branch; its text does.
        assert_eq!(merged.base_branch, "milestone/m2-tools");
        assert!(merged.closes.is_empty());
        assert_eq!(closing_numbers(&merged.body), [1012].into());
    }

    #[test]
    fn a_landed_pr_still_knows_its_checks_and_threads() {
        let read = recorded();
        let seen = |number| {
            let pr = read.pr(number).unwrap();
            (pr.ci, pr.resolved_threads, pr.unresolved_threads)
        };
        // Only among those merged last, only in the round's branch, and in both.
        assert_eq!(seen(1105), (CiStatus::Success, 0, 0));
        assert_eq!(seen(995), (CiStatus::Success, 0, 0));
        assert_eq!(seen(1064), (CiStatus::Failure, 2, 0));
        assert_eq!(seen(1042), (CiStatus::Success, 0, 0), "the round's own");
    }

    #[test]
    fn a_red_pr_has_failed_only_when_its_checks_say_so_one_by_one() {
        let mut prs = recorded().prs;
        assert_eq!(red(&prs), [1064, 1106]);
        doubt_failures(&mut prs);
        let now = |number| prs.iter().find(|pr| pr.number == number).unwrap().ci;
        assert_eq!(now(1106), CiStatus::Pending, "nothing to fix yet");
        assert_eq!(now(1064), CiStatus::Failure, "nobody fixes a merged one");

        let check = |run, conclusion: &str| {
            json!({ "status": "COMPLETED", "conclusion": conclusion, "checkSuite": {
                "workflowRun": { "runNumber": run, "event": "push", "workflow": { "id": "W_1" } }
            } })
        };
        let rollup = |checks: [Value; 2]| json!({ "state": "FAILURE", "contexts": { "totalCount": 2, "nodes": checks } });
        let replaced = rollup([check(7, "CANCELLED"), check(8, "SUCCESS")]);
        let failed = rollup([check(8, "SUCCESS"), check(8, "FAILURE")]);
        let data: CompareData = serde_json::from_value(json!({ "repository": {
            "pr1106": { "number": 1106, "baseRef": null },
            "red1064": { "number": 1064, "statusCheckRollup": replaced },
            "red1106": { "number": 1106, "statusCheckRollup": failed },
            "red9": { "number": 9, "statusCheckRollup": null },
        } }))
        .unwrap();
        let expected = [(1064, CiStatus::Success), (1106, CiStatus::Failure)];
        assert_eq!(data.checks(), HashMap::from(expected));
        assert!(data.behind().is_empty());
    }

    #[test]
    fn everyone_who_said_something_in_a_review_is_known() {
        let read = recorded();
        let open = read.pr(1106).unwrap();
        // An approval without a word is none. Without a text, but no approval, it has comments on
        // lines or answers in a thread.
        assert_eq!(open.reviewers, ["owner", "bob", "ghost"]);
        assert_eq!(open.comment_authors, ["owner", "alice"], "apart from these");
        let said: Vec<_> = open
            .findings
            .iter()
            .map(|said| (said.author.as_str(), said.text.as_str()))
            .collect();
        assert_eq!(
            said,
            [
                ("owner", "One finding."),
                ("bob", "This deletes user data."),
                (
                    "owner",
                    "Not blocking: `list.rs` line 12 could use a slice."
                ),
                ("alice", "Does it also scroll with the keyboard?"),
            ]
        );
        assert!(open.findings.iter().all(|said| said.path.is_none()));
        assert!(open.findings[1].url.ends_with("#pullrequestreview-5510003"));
        assert_eq!(read.pr(1064).unwrap().findings, [], "it is merged");
    }

    #[test]
    fn the_recorded_prs_find_their_issues() {
        let mut read = recorded();
        let known = Known {
            rounds: BTreeMap::from([(
                "M54: UI for tools".to_owned(),
                "milestone/m2-tools".to_owned(),
            )]),
            ..Known::default()
        };
        link_prs(&mut read, &known);
        let prs = |number| -> Vec<u64> {
            let issue = read.issue(number).unwrap();
            issue.pull_requests.iter().map(|pr| pr.number).collect()
        };
        assert_eq!(prs(1011), [1106]);
        // 1042 is the round's PR, 1107 comes from a fork.
        assert_eq!(prs(1010), [0; 0]);
        assert_eq!(read.issue(1010).unwrap().target, "milestone/m2-tools");
    }

    /// GitHub refuses a query with an unused variable or fragment, or a placeholder.
    fn is_sound(query: &str) {
        assert_eq!(query.matches('{').count(), query.matches('}').count());
        assert_eq!(query.matches('(').count(), query.matches(')').count());
        assert!(!query.contains("AFTER") && !query.contains("BRANCH"));
        assert_eq!(
            query.contains("fragment pr on"),
            query.contains("...pr"),
            "{query}"
        );
        let declared = query.split_once(')').unwrap().0;
        for variable in declared.split('$').skip(1) {
            let name = variable.split(':').next().unwrap();
            assert!(
                query.matches(&format!("${name}")).count() > 1,
                "{name} is not used: {query}"
            );
        }
    }

    #[test]
    fn a_snapshot_is_one_query_whatever_branches_it_asks_for() {
        let none = snapshot_query(0);
        is_sound(&none);
        // The default branch comes with it, without all that ever merged there.
        assert!(none.contains("defaultBranchRef { name target { oid } }"));
        assert!(!none.contains("baseRefName:"), "{none}");
        let query = snapshot_query(2);
        is_sound(&query);
        assert!(query.contains("$b0: String!, $r0: String!, $b1: String!, $r1: String!"));
        assert!(query.contains("b1: repository(owner: $owner, name: $name)"));
        assert!(query.contains("pullRequests(first: 50, states: MERGED, baseRefName: $b1)"));
        assert!(query.contains("ref(qualifiedName: $r1)"));
        // What the owner decides by is still there once a PR merged.
        for connection in [OPEN_PRS, MERGED_PRS, INTO] {
            assert!(connection.contains("...pr"));
        }
        assert!(
            PR_FRAGMENT.contains("reviewThreads(") && PR_FRAGMENT.contains("statusCheckRollup")
        );
        assert!(OPEN_PRS.contains("reviews(last: 100"));
    }

    #[test]
    fn a_later_page_goes_on_after_the_cursor() {
        for connection in [MILESTONES, ISSUES, OPEN_PRS, INTO, LABELS] {
            let query = page_query(connection);
            is_sound(&query);
            assert!(query.contains(", after: $after)"), "{query}");
        }
        assert!(page_query(INTO).contains("baseRefName: $branch, after: $after"));

        let data: PageData<Label> = data(
            r#"{"data":{"repository":{"page":{
                "pageInfo":{"hasNextPage":true,"endCursor":"c1"},
                "nodes":[{"name":"bug"},{"name":"needs-design"}]}}}}"#,
        );
        let page = data.repository.unwrap().page;
        assert_eq!(page.nodes.len(), 2);
        assert_eq!(page.page_info.next(), Some(Some("c1".to_owned())));
        let last = PageInfo {
            has_next_page: false,
            end_cursor: Some("c2".to_owned()),
        };
        assert_eq!(last.next(), None);
    }

    #[test]
    fn a_repository_nobody_may_push_to_or_without_commits_says_so() {
        let node = |permission: Option<&str>, archived, default: Option<&str>| RepoNode {
            name_with_owner: "o/r".to_owned(),
            is_archived: archived,
            viewer_permission: permission.map(str::to_owned),
            merge_commit_allowed: false,
            squash_merge_allowed: true,
            rebase_merge_allowed: true,
            default_branch_ref: default.map(|name| RefName {
                name: name.to_owned(),
                target: Target {
                    oid: "m0".to_owned(),
                },
            }),
        };
        let can_push = |permission, archived| {
            let repo = node(permission, archived, Some("main")).read().unwrap();
            assert_eq!(repo.methods, [MergeMethod::Squash, MergeMethod::Rebase]);
            repo.can_push
        };
        assert!(can_push(Some("WRITE"), false) && can_push(Some("MAINTAIN"), false));
        assert!(!can_push(Some("TRIAGE"), false) && !can_push(None, false));
        assert!(!can_push(Some("ADMIN"), true));
        let empty = node(Some("ADMIN"), false, None).read().unwrap_err();
        assert_eq!(empty.to_string(), "o/r has no commits yet");
    }

    #[test]
    fn the_comparison_covers_every_open_pr_in_one_query() {
        let heads = BTreeMap::from([(6, "b44f"), (9, "dead")]);
        let query = compare_query(&heads, &[], &[]);
        assert!(query.contains(
            r#"pr6: pullRequest(number: 6) { number baseRef { compare(headRef: "b44f") { aheadBy behindBy } } }"#
        ));
        assert!(query.contains("pr9: pullRequest(number: 9)"), "{query}");
        assert!(!query.contains("nodes(ids:") && !query.contains("red"));
        is_sound(&query);

        // A merged PR can be red too.
        let query = compare_query(&heads, &[4, 6], &[]);
        is_sound(&query);
        assert!(query.contains("red4: pullRequest(number: 4) { number statusCheckRollup {"));
        assert_eq!(query.matches("contexts(").count(), 2);

        // GitHub takes 100 ids at once.
        let query = compare_query(&heads, &[], &["T_a"; 101]);
        is_sound(&query);
        assert!(query.contains(r#"t1: nodes(ids: ["T_a"]) { ... on PullRequestReviewThread"#));
        assert_eq!(query.matches("T_a").count(), 101);
    }

    #[test]
    fn a_review_thread_is_shown_with_its_first_comment() {
        let threads = |count: usize| -> Vec<ReviewThread> {
            let thread = |index: usize| ReviewThread {
                id: format!("T_{index}"),
                is_resolved: index == 0,
                path: format!("src/{index}.rs"),
            };
            (0..count).map(thread).collect()
        };
        let mut pr = fake::green_pr(9);
        let before = Remark {
            path: None,
            author: "bob".to_owned(),
            text: "All of it is wrong.".to_owned(),
            url: "https://github.com/o/r/pull/9#pullrequestreview-1".to_owned(),
        };
        pr.findings = vec![before.clone()];
        pr.reviewers = vec!["bob".to_owned()];
        // `null` is one that went meanwhile. GitHub names it among the errors.
        let reply: GraphqlReply<CompareData> = serde_json::from_str(
            r#"{"data":{"repository":{"pr9":{"number":9,"baseRef":null}},
                "t0":[
                    {"id":"T_0","comments":{"nodes":[{"author":{"login":"eve"},
                        "body":"Fixed since.","url":"https://github.com/o/r/pull/9#discussion_r1"}]}},
                    {"id":"T_1","comments":{"nodes":[{"author":{"login":"owner"},
                        "body":"The lock is held.\r\n\r\n<!-- afterhours -->",
                        "url":"https://github.com/o/r/pull/9#discussion_r2"}]}},
                    null],
                "t1":[{"id":"T_3","comments":{"nodes":[]}}]},
                "errors":[{"type":"NOT_FOUND","message":"Could not resolve to a node"}]}"#,
        )
        .unwrap();
        let mut data = reply.data.unwrap();
        add_threads(&mut pr, threads(4), &mut data.threads());
        let open = Remark {
            path: Some("src/1.rs".to_owned()),
            author: "owner".to_owned(),
            text: "The lock is held.".to_owned(),
            url: "https://github.com/o/r/pull/9#discussion_r2".to_owned(),
        };
        assert_eq!(pr.findings, [open, before]);
        // The resolved one too: a session resolves threads, whoever began them.
        assert_eq!(pr.reviewers, ["bob", "eve", "owner"]);

        let said = |thread: ReviewThread| {
            let first = SaidNode {
                author: None,
                body: "x".to_owned(),
                url: String::new(),
                state: None,
            };
            (thread.id, first)
        };
        let mut many = fake::green_pr(9);
        let mut begin = threads(60).into_iter().map(said).collect();
        add_threads(&mut many, threads(60), &mut begin);
        assert_eq!(many.findings.len(), MOST_FINDINGS);
        assert_eq!(many.reviewers.len(), 60);
    }

    #[test]
    fn nobody_asks_for_the_threads_of_a_pr_from_a_fork() {
        let data: SnapshotData = data(SNAPSHOT);
        let node = data.repository.unwrap();
        let pages = Pages {
            milestones: Vec::new(),
            issues: Vec::new(),
            prs: node
                .open
                .nodes
                .into_iter()
                .chain(node.merged.nodes)
                .collect(),
            branches: BTreeMap::new(),
        };
        let threads = pages.threads();
        assert_eq!(threads.keys().collect::<Vec<_>>(), [&1106]);
        let ids: Vec<&str> = threads[&1106].iter().map(|on| on.id.as_str()).collect();
        assert_eq!(ids, ["PRRT_kwDOx5a1", "PRRT_kwDOx5a2"]);
    }

    #[test]
    fn a_comparison_reply_gives_the_commits_behind() {
        // 6 as the sandbox trial saw it; 7 lost its base branch; 8's head is unknown.
        let data: CompareData = data(
            r#"{"data":{"repository":{
                "pr5":{"number":5,"baseRef":{"compare":{"aheadBy":1,"behindBy":0}}},
                "pr6":{"number":6,"baseRef":{"compare":{"aheadBy":2,"behindBy":1}}},
                "pr7":{"number":7,"baseRef":null},
                "pr8":{"number":8,"baseRef":{"compare":{"aheadBy":0,"behindBy":0}}},
                "pr10":null}}}"#,
        );
        assert_eq!(data.behind(), HashMap::from([(5, 0), (6, 1)]));
    }

    #[test]
    fn a_pr_alone_says_where_it_goes_and_what_its_head_was_made_from() {
        let read = |json: &str| data::<PrNowData>(json).pr();
        let found = read(
            r#"{"data":{"repository":{"pullRequest":{"state":"OPEN","baseRefName":"milestone/m1",
                "headRefOid":"c3","commits":{"nodes":[{"commit":{"oid":"c3",
                "parents":{"nodes":[{"oid":"a1"},{"oid":"b2"}]}}}]}}}}}"#,
        );
        let expected = PrNow {
            state: PrState::Open,
            base_branch: "milestone/m1".to_owned(),
            head_commit: "c3".to_owned(),
            head_parents: vec!["a1".to_owned(), "b2".to_owned()],
        };
        assert_eq!(found, Some(expected));
        assert_eq!(
            read(r#"{"data":{"repository":{"pullRequest":null}}}"#),
            None
        );
        is_sound(PR_NOW_QUERY);
        is_sound(BRANCH_RULES_QUERY);
    }

    #[test]
    fn a_branch_knows_its_newest_closed_pr() {
        let read = |json: &str| data::<ClosedPrData>(json).pr();
        let one = r#"{"data":{"repository":{"pullRequests":{"nodes":[
            {"number":7,"isCrossRepository":false},{"number":9,"isCrossRepository":true}]}}}}"#;
        assert_eq!(read(one), Some(Some(7)));
        let none = r#"{"data":{"repository":{"pullRequests":{"nodes":[]}}}}"#;
        assert_eq!(read(none), Some(None));
        assert_eq!(read(r#"{"data":{"repository":null}}"#), None);
        is_sound(CLOSED_PR_QUERY);
    }

    #[test]
    fn a_branch_takes_the_methods_that_all_its_rules_allow() {
        use MergeMethod::{Merge, Rebase, Squash};
        let read = |branch: &str| {
            let json = format!(r#"{{"data":{{"repository":{{"ref":{branch}}}}}}}"#);
            data::<RulesData>(&json).methods()
        };
        let all = [Merge, Squash, Rebase];
        assert_eq!(read("null"), all, "no such branch");
        assert_eq!(read(r#"{"refUpdateRule":null,"rules":{"nodes":[]}}"#), all);
        let linear = r#"{"refUpdateRule":{"requiresLinearHistory":true},"rules":{"nodes":[]}}"#;
        assert_eq!(read(linear), [Squash, Rebase]);
        let ruled = |rules: &str| {
            let update = r#""refUpdateRule":{"requiresLinearHistory":false}"#;
            read(&format!(r#"{{{update},"rules":{{"nodes":[{rules}]}}}}"#))
        };
        let checks = r#"{"type":"REQUIRED_STATUS_CHECKS","parameters":{}}"#;
        assert_eq!(ruled(checks), all);
        let linear = r#"{"type":"REQUIRED_LINEAR_HISTORY","parameters":null}"#;
        assert_eq!(ruled(linear), [Squash, Rebase]);
        let of = |methods: &str| {
            format!(r#"{{"type":"PULL_REQUEST","parameters":{{"allowedMergeMethods":{methods}}}}}"#)
        };
        let two = of(r#"["MERGE","SQUASH"]"#);
        assert_eq!(ruled(&two), [Merge, Squash]);
        assert_eq!(ruled(&format!("{checks},{linear},{two}")), [Squash]);
        assert_eq!(ruled(&of(r#"["REBASE"]"#)), [Rebase]);
    }

    #[test]
    fn recent_comments_are_read_from_an_issue_or_a_pr() {
        let read = |json: &str| data::<RecentCommentsData>(json).comments();
        let comments = read(
            r#"{"data":{"repository":{"issueOrPullRequest":{"comments":{"nodes":[
                {"author":{"login":"owner"},"body":"a"},{"author":null,"body":"b"}]}}}}}"#,
        );
        let expected = [(Some("owner"), "a"), (None, "b")].map(|(author, body)| CommentText {
            author: author.map(str::to_owned),
            body: body.to_owned(),
        });
        assert_eq!(comments.unwrap(), expected);
        assert!(read(r#"{"data":{"repository":{"issueOrPullRequest":null}}}"#).is_none());
    }

    #[test]
    fn a_draft_is_read_with_its_id() {
        let data: DraftData =
            data(r#"{"data":{"repository":{"pullRequest":{"id":"PR_kwDO1","isDraft":true}}}}"#);
        let draft = data.repository.unwrap().pull_request.unwrap();
        assert!(draft.is_draft);
        assert_eq!(draft.id, "PR_kwDO1");
    }

    #[test]
    fn an_error_shows_githubs_message_not_its_page() {
        assert_eq!(
            error_message(r#"{"message":"Validation Failed","errors":[]}"#),
            "Validation Failed"
        );
        assert_eq!(
            error_message(
                r#"{"message":"Validation Failed","errors":[
                    {"resource":"PullRequest","code":"custom","message":"No commits between main and x"},
                    {"resource":"PullRequest","code":"invalid"},"plain"]}"#
            ),
            "Validation Failed: No commits between main and x, plain"
        );
        assert_eq!(
            error_message("<!DOCTYPE html><html>Unicorn!</html>"),
            "an HTML page"
        );
        assert_eq!(error_message(&"x".repeat(500)).len(), 200);
    }

    fn answer(status: u16, headers: &[(&'static str, &str)], body: &str) -> anyhow::Error {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(*name, value.parse().unwrap());
        }
        let status = StatusCode::from_u16(status).unwrap();
        // The driver adds what it was doing.
        anyhow::Error::new(refusal(status, &map, body)).context("cannot merge PR #9")
    }

    #[test]
    fn an_error_says_whether_github_was_away_or_refused() {
        for (status, headers, body) in [
            (500, &[][..], ""),
            (502, &[], "<html>Unicorn!</html>"),
            (503, &[], ""),
            (429, &[], r#"{"message":"slow down"}"#),
            (403, &[("x-ratelimit-remaining", "0")], "{}"),
            (403, &[("retry-after", "60")], "{}"),
            (
                403,
                &[],
                r#"{"message":"You have exceeded a secondary rate limit."}"#,
            ),
        ] {
            let error = answer(status, headers, body);
            assert!(is_offline(&error), "{error:#}");
        }
        for (status, body) in [
            (401, r#"{"message":"Bad credentials"}"#),
            (403, r#"{"message":"Resource not accessible"}"#),
            (404, r#"{"message":"Not Found"}"#),
            (405, r#"{"message":"Pull Request is not mergeable"}"#),
            (409, ""),
            (422, r#"{"message":"Validation Failed"}"#),
        ] {
            let error = answer(status, &[("x-ratelimit-remaining", "4000")], body);
            assert!(!is_offline(&error), "{error:#}");
        }
        assert!(!is_offline(&anyhow!("not GitHub at all")));
        let error = answer(405, &[], r#"{"message":"Pull Request is not mergeable"}"#);
        assert_eq!(
            format!("{error:#}"),
            "cannot merge PR #9: GitHub answered 405 Method Not Allowed: \
             Pull Request is not mergeable"
        );
    }

    #[tokio::test]
    async fn no_connection_is_offline() {
        // Nothing listens on this port of this PC.
        let error = reqwest::Client::new()
            .get("http://127.0.0.1:9/")
            .send()
            .await
            .unwrap_err();
        let error = anyhow::Error::new(Failure::unreachable(error)).context("cannot read #1");
        assert!(is_offline(&error));
        let shown = format!("{error:#}");
        assert!(
            shown.starts_with("cannot read #1: cannot reach GitHub: ") && !shown.contains("127"),
            "{shown}"
        );
        // The same for everyone who shared the read.
        assert!(is_offline(&anyhow::Error::new(Failure::shared(&error))));
    }

    #[test]
    fn graphqls_own_errors_say_the_same() {
        let error = |json: &str| {
            let reply: GraphqlReply<Value> = serde_json::from_str(json).unwrap();
            reply.all().unwrap_err()
        };
        let limited = error(
            r#"{"data":null,"errors":[{"type":"RATE_LIMITED","message":"API rate limit exceeded"}]}"#,
        );
        assert!(is_offline(&limited));
        let broken =
            error(r#"{"errors":[{"message":"Something went wrong while executing your query."}]}"#);
        assert!(is_offline(&broken));
        let missing = error(
            r#"{"data":{"repository":null},"errors":[{"type":"NOT_FOUND",
                "message":"Could not resolve to a Repository with the name 'o/r'."}]}"#,
        );
        assert!(!is_offline(&missing));
        assert_eq!(
            missing.to_string(),
            "GitHub GraphQL error: Could not resolve to a Repository with the name 'o/r'."
        );
    }

    #[test]
    fn a_missing_branch_and_a_refused_draft_are_told_from_other_refusals() {
        let gone = answer(422, &[], r#"{"message":"Reference does not exist"}"#);
        assert!(is_missing_ref(&gone));
        assert!(is_missing_ref(&answer(
            404,
            &[],
            r#"{"message":"Not Found"}"#
        )));
        assert!(!is_missing_ref(&answer(
            422,
            &[],
            r#"{"message":"Protected"}"#
        )));
        let drafts = r#"{"message":"Validation Failed","errors":[{"code":"custom",
            "message":"Draft pull requests are not supported in this repository."}]}"#;
        assert!(allows_no_drafts(&answer(422, &[], drafts)));
        assert!(!allows_no_drafts(&answer(422, &[], "{}")));
    }

    #[test]
    fn a_name_stays_one_part_of_the_address() {
        let github = GraphqlGithub {
            http: reqwest::Client::new(),
            owner: "o".to_owned(),
            name: "r".to_owned(),
            token: tokio::sync::Mutex::default(),
        };
        let url = |parts: &[&'static str]| github.url(parts.iter().copied()).to_string();
        assert_eq!(
            url(&["issues", "7", "labels", "area/ui #1?"]),
            "https://api.github.com/repos/o/r/issues/7/labels/area%2Fui%20%231%3F"
        );
        assert_eq!(
            url(&["git", "refs", "heads", "milestone", "m1"]),
            "https://api.github.com/repos/o/r/git/refs/heads/milestone/m1"
        );
    }

    #[test]
    fn githubs_times_are_unix_seconds() {
        for (time, seconds) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2000-02-29T12:00:00Z", 951_825_600),
            ("2026-12-05T14:03:59Z", 1_796_479_439),
            ("2027-01-03T00:00:00Z", 1_798_934_400),
        ] {
            assert_eq!(unix(time), Some(seconds), "{time}");
        }
        for wrong in [
            "",
            "yesterday",
            "2026-13-01T00:00:00Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(unix(wrong), None, "{wrong}");
        }
    }

    /// Reads a real repository, and writes nothing. Run it by hand after a change to the
    /// queries: `AFTERHOURS_REPO=owner/name cargo test -- --ignored a_real_repository`.
    #[tokio::test]
    #[ignore = "reads from GitHub"]
    async fn a_real_repository_is_read() {
        let repo = std::env::var("AFTERHOURS_REPO").expect("AFTERHOURS_REPO is not set");
        let asked = std::env::var("AFTERHOURS_BRANCH").unwrap_or_default();
        let github = GraphqlGithub::connect(&repo).await.unwrap();
        let branches = [asked, "no/such-branch".to_owned()];
        let read = github.snapshot(&branches).await.unwrap();
        println!("{:?}", read.repo);
        println!("branches: {:?}", read.branches);
        for milestone in &read.milestones {
            println!("{milestone:?}");
        }
        println!("{} issues, {} PRs", read.issues.len(), read.prs.len());
        for pr in &read.prs {
            println!(
                "#{} {:?} {} -> {} closes {:?} by text {:?}, {:?} {:?} {:?}, threads {} + {}, \
                 reviewers {:?}",
                pr.number,
                pr.state,
                pr.head_branch,
                pr.base_branch,
                pr.closes,
                closing_numbers(&pr.body),
                pr.ci,
                pr.merge_state,
                pr.behind,
                pr.unresolved_threads,
                pr.resolved_threads,
                pr.reviewers,
            );
            for said in &pr.findings {
                println!("    {said:?}");
            }
        }
        println!("{} labels", github.labels().await.unwrap().len());
        if let Some(pr) = read.prs.last() {
            println!("{:?}", github.pr_now(pr.number).await.unwrap());
        }
        for branch in [&read.repo.default_branch, "no/such-branch"] {
            let methods = github.branch_methods(branch).await.unwrap();
            println!("{branch} takes {methods:?}");
        }
    }
}
