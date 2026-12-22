//! GitHub access: a milestone's issues, "Blocked by" relations, labels, linked PRs and CI
//! status, and the driver's own writes: the `needs-design` label of its safety net, and
//! updating and merging the PRs the merge gate lets through.
//!
//! The pipeline depends on the [`Github`] trait only. [`GraphqlGithub`] is the real
//! implementation: one paginated GraphQL query per poll and REST for writes, with the token
//! from `gh auth token`. Tests use [`fake::FakeGithub`] and never call the network.
//! Design doc: "Picking issues", "Merging", "Stack and structure" (GitHub row).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;

use crate::model::MilestoneInfo;

/// A comment as [`Github::recent_comments`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentText {
    /// The author's login; `None` for a deleted account.
    pub author: Option<String>,
    pub body: String,
}

/// One issue of a milestone, with everything the picker and the dashboard groups read.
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
    /// GitHub's native "Blocked by" relations of this issue.
    pub blocked_by: Vec<Relation>,
    /// The issues this one blocks (the other side of their "Blocked by").
    pub blocking: Vec<Relation>,
    /// PRs that close this issue when merged, open or not.
    pub pull_requests: Vec<PullRequest>,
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

/// A PR that closes an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
    /// Login of the PR's author; `None` when the account was deleted.
    pub author: Option<String>,
    pub state: PrState,
    pub draft: bool,
    pub head_branch: String,
    pub head_commit: String,
    /// The branch the PR merges into.
    pub base_branch: String,
    /// CI on the head commit.
    pub ci: CiStatus,
    pub resolved_threads: u32,
    pub unresolved_threads: u32,
    pub merge_state: MergeState,
    /// How many commits of its base branch the head lacks. GitHub reports
    /// [`MergeState::Behind`] only under strict branch protection, so the driver compares
    /// the two itself. `None` when it could not, or for a PR that is not open.
    pub behind: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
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

/// What the pipeline reads from and writes to GitHub.
pub trait Github: Send + Sync + 'static {
    /// All issues of the milestone with this title, open and closed.
    fn milestone_issues(
        &self,
        milestone: &str,
    ) -> impl Future<Output = anyhow::Result<Vec<Issue>>> + Send;

    /// The repository's open milestones, the most recently changed first.
    fn milestones(&self) -> impl Future<Output = anyhow::Result<Vec<MilestoneInfo>>> + Send;

    /// Assigns the issue to `login`: the driver's claim.
    fn assign(&self, issue: u64, login: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Takes `login` off the issue's assignees; one who is not assigned is fine.
    fn unassign(&self, issue: u64, login: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Removes a label from an issue; a label it does not have is fine.
    fn remove_label(
        &self,
        issue: u64,
        label: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Adds a label to an issue; a label it already has is fine.
    fn add_label(&self, issue: u64, label: &str)
    -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Comments on an issue or a PR as the owner.
    fn comment(&self, number: u64, text: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// The newest comments on an issue or a PR, oldest first.
    fn recent_comments(
        &self,
        number: u64,
    ) -> impl Future<Output = anyhow::Result<Vec<CommentText>>> + Send;

    /// The names of the repository's labels.
    fn labels(&self) -> impl Future<Output = anyhow::Result<Vec<String>>> + Send;

    /// Creates a label in the repository.
    fn create_label(&self, label: &NewLabel) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Merges its base branch into PR `pr` (GitHub's update-branch), only while its head is still
    /// `head`.
    fn update_branch(&self, pr: u64, head: &str)
    -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Makes PR `pr` merge into `base` instead of the branch it was stacked on.
    fn retarget(&self, pr: u64, base: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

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

/// The login `gh` is signed in as: the default owner.
pub async fn gh_login() -> anyhow::Result<String> {
    gh(&["api", "user", "--jq", ".login"]).await
}

async fn gh_token() -> anyhow::Result<String> {
    gh(&["auth", "token"]).await
}

async fn gh(args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("gh")
        .args(args)
        .output()
        .await
        .context("cannot run `gh`; is the GitHub CLI installed and on PATH?")?;
    if !output.status.success() {
        bail!(
            "`gh {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8(output.stdout)?.trim().to_owned();
    if text.is_empty() {
        bail!("`gh {}` printed nothing", args.join(" "));
    }
    Ok(text)
}

const GRAPHQL_URL: &str = "https://api.github.com/graphql";
const REST_URL: &str = "https://api.github.com";

/// The real [`Github`]: GraphQL over `reqwest`, token from `gh auth token`.
pub struct GraphqlGithub {
    http: reqwest::Client,
    owner: String,
    name: String,
    token: tokio::sync::Mutex<String>,
    /// Milestone numbers by title; a milestone's number never changes.
    milestones: Mutex<HashMap<String, u64>>,
}

impl GraphqlGithub {
    /// Connects to `repo` (`owner/name`), reading the token from `gh auth token`.
    pub async fn connect(repo: &str) -> anyhow::Result<Self> {
        let (owner, name) = repo
            .split_once('/')
            .filter(|(owner, name)| !owner.is_empty() && !name.is_empty())
            .ok_or_else(|| anyhow!("`[project] repo` must be owner/name, got {repo:?}"))?;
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
            milestones: Mutex::new(HashMap::new()),
        })
    }

    /// Runs one GraphQL query.
    async fn query<T: serde::de::DeserializeOwned>(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> anyhow::Result<T> {
        let body = json!({ "query": query, "variables": variables });
        let response = self.send(Method::POST, GRAPHQL_URL, &body).await?;
        let reply: GraphqlReply<T> = response.json().await?;
        if let Some(error) = reply.errors.first() {
            bail!("GitHub GraphQL error: {}", error.message);
        }
        reply.data.ok_or_else(|| anyhow!("GitHub returned no data"))
    }

    /// Sends `body` as JSON. On a 401 it reads the token again and retries once; any other
    /// answer but a success is an error.
    async fn send(
        &self,
        method: Method,
        url: &str,
        body: &serde_json::Value,
    ) -> anyhow::Result<reqwest::Response> {
        let mut retried = false;
        loop {
            let token = self.token.lock().await.clone();
            let response = self
                .http
                .request(method.clone(), url)
                .bearer_auth(&token)
                .header("accept", "application/vnd.github+json")
                .json(body)
                .send()
                .await
                .context("cannot reach GitHub")?;
            if response.status() == StatusCode::UNAUTHORIZED && !retried {
                retried = true;
                *self.token.lock().await = gh_token().await?;
                continue;
            }
            let status = response.status();
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                return Err(anyhow::Error::new(HttpError {
                    status,
                    message: error_message(&text),
                }));
            }
            return Ok(response);
        }
    }

    /// Fills in [`PullRequest::behind`] of every open PR, with one query for all of them.
    /// A PR GitHub cannot compare is left without an answer.
    async fn compare_with_base(&self, issues: &mut [Issue]) -> anyhow::Result<()> {
        let heads: BTreeMap<u64, String> = issues
            .iter()
            .flat_map(|issue| &issue.pull_requests)
            .filter(|pr| pr.state == PrState::Open)
            .map(|pr| (pr.number, pr.head_commit.clone()))
            .collect();
        if heads.is_empty() {
            return Ok(());
        }
        let body = json!({
            "query": compare_query(&heads),
            "variables": { "owner": self.owner, "name": self.name },
        });
        let response = self.send(Method::POST, GRAPHQL_URL, &body).await?;
        let reply: GraphqlReply<CompareData> = response.json().await?;
        if let Some(error) = reply.errors.first() {
            tracing::warn!("GitHub cannot compare every open PR: {}", error.message);
        }
        let behind = reply.data.map(CompareData::behind).unwrap_or_default();
        for pr in issues.iter_mut().flat_map(|i| &mut i.pull_requests) {
            if pr.state == PrState::Open {
                pr.behind = behind.get(&pr.number).copied();
            }
        }
        Ok(())
    }

    fn issue_url(&self, issue: u64, rest: &str) -> String {
        format!(
            "{REST_URL}/repos/{}/{}/issues/{issue}/{rest}",
            self.owner, self.name
        )
    }

    async fn milestone_number(&self, title: &str) -> anyhow::Result<u64> {
        if let Some(number) = self.cached_milestone(title) {
            return Ok(number);
        }
        let data: MilestonesData = self
            .query(
                MILESTONES_QUERY,
                json!({ "owner": self.owner, "name": self.name, "title": title }),
            )
            .await?;
        let repository = data
            .repository
            .ok_or_else(|| anyhow!("repository {}/{} not found", self.owner, self.name))?;
        let number = repository
            .milestones
            .nodes
            .into_iter()
            .find(|milestone| milestone.title == title)
            .map(|milestone| milestone.number)
            .ok_or_else(|| {
                anyhow!(
                    "no milestone titled {title:?} in {}/{}",
                    self.owner,
                    self.name
                )
            })?;
        self.milestones
            .lock()
            .expect("milestone cache poisoned")
            .insert(title.to_owned(), number);
        Ok(number)
    }

    fn cached_milestone(&self, title: &str) -> Option<u64> {
        self.milestones
            .lock()
            .expect("milestone cache poisoned")
            .get(title)
            .copied()
    }
}

impl Github for GraphqlGithub {
    async fn milestone_issues(&self, milestone: &str) -> anyhow::Result<Vec<Issue>> {
        let asked = milestone;
        let number = self.milestone_number(milestone).await?;
        let mut issues = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let data: IssuesData = self
                .query(
                    ISSUES_QUERY,
                    json!({
                        "owner": self.owner,
                        "name": self.name,
                        "milestone": number,
                        "after": after,
                    }),
                )
                .await?;
            let repository = data
                .repository
                .ok_or_else(|| anyhow!("repository {}/{} not found", self.owner, self.name))?;
            let repo = repository.name_with_owner;
            let milestone = repository
                .milestone
                .ok_or_else(|| anyhow!("milestone {milestone:?} is gone"))?;
            let title = milestone.title;
            if title != asked {
                bail!("milestone {asked:?} is now called {title:?}: remove it and add it again");
            }
            let page = milestone.issues;
            issues.extend(
                page.nodes
                    .into_iter()
                    .map(|node| node.into_issue(&title, &repo)),
            );
            if !page.page_info.has_next_page {
                break;
            }
            after = page.page_info.end_cursor;
        }
        // Without the comparison no PR merges, but everything else goes on.
        if let Err(error) = self.compare_with_base(&mut issues).await {
            tracing::warn!("cannot compare the open PRs with their base branches: {error:#}");
        }
        Ok(issues)
    }

    async fn milestones(&self) -> anyhow::Result<Vec<MilestoneInfo>> {
        let data: OpenMilestonesData = self
            .query(
                OPEN_MILESTONES_QUERY,
                json!({ "owner": self.owner, "name": self.name }),
            )
            .await?;
        Ok(data
            .repository
            .ok_or_else(|| anyhow!("repository {}/{} not found", self.owner, self.name))?
            .milestones
            .nodes
            .into_iter()
            .map(|node| MilestoneInfo {
                title: node.title,
                url: node.url,
                open_issues: node.open.total_count,
                closed_issues: node.closed.total_count,
            })
            .collect())
    }

    async fn assign(&self, issue: u64, login: &str) -> anyhow::Result<()> {
        let response = self
            .send(
                Method::POST,
                &self.issue_url(issue, "assignees"),
                &json!({ "assignees": [login] }),
            )
            .await
            .with_context(|| format!("cannot assign #{issue} to {login}"))?;
        // GitHub silently ignores a login that cannot be assigned.
        let reply: AssignReply = response.json().await?;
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
        self.send(
            Method::DELETE,
            &self.issue_url(issue, "assignees"),
            &json!({ "assignees": [login] }),
        )
        .await
        .with_context(|| format!("cannot unassign {login} from #{issue}"))?;
        Ok(())
    }

    async fn remove_label(&self, issue: u64, label: &str) -> anyhow::Result<()> {
        let url = self.issue_url(issue, &format!("labels/{label}"));
        match self.send(Method::DELETE, &url, &json!({})).await {
            Ok(_) => Ok(()),
            Err(error)
                if error
                    .downcast_ref::<HttpError>()
                    .is_some_and(|e| e.status == StatusCode::NOT_FOUND) =>
            {
                Ok(())
            }
            Err(error) => {
                Err(error).with_context(|| format!("cannot remove the label {label:?} of #{issue}"))
            }
        }
    }

    async fn add_label(&self, issue: u64, label: &str) -> anyhow::Result<()> {
        let url = self.issue_url(issue, "labels");
        self.send(Method::POST, &url, &json!({ "labels": [label] }))
            .await
            .with_context(|| format!("cannot add the label {label:?} to #{issue}"))?;
        Ok(())
    }

    async fn comment(&self, number: u64, text: &str) -> anyhow::Result<()> {
        let url = self.issue_url(number, "comments");
        self.send(Method::POST, &url, &json!({ "body": text }))
            .await
            .with_context(|| format!("cannot comment on #{number}"))?;
        Ok(())
    }

    async fn recent_comments(&self, number: u64) -> anyhow::Result<Vec<CommentText>> {
        let data: RecentCommentsData = self
            .query(
                RECENT_COMMENTS_QUERY,
                json!({ "owner": self.owner, "name": self.name, "number": number }),
            )
            .await
            .with_context(|| format!("cannot read the comments on #{number}"))?;
        data.comments()
            .ok_or_else(|| anyhow!("#{number} not found in {}/{}", self.owner, self.name))
    }

    async fn labels(&self) -> anyhow::Result<Vec<String>> {
        let mut names = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let data: LabelsData = self
                .query(
                    LABELS_QUERY,
                    json!({ "owner": self.owner, "name": self.name, "after": after }),
                )
                .await?;
            let page = data
                .repository
                .ok_or_else(|| anyhow!("repository {}/{} not found", self.owner, self.name))?
                .labels;
            names.extend(page.nodes.into_iter().map(|label| label.name));
            if !page.page_info.has_next_page {
                return Ok(names);
            }
            after = page.page_info.end_cursor;
        }
    }

    async fn create_label(&self, label: &NewLabel) -> anyhow::Result<()> {
        let url = format!("{REST_URL}/repos/{}/{}/labels", self.owner, self.name);
        let body = json!({
            "name": label.name,
            "color": label.color,
            "description": label.description,
        });
        self.send(Method::POST, &url, &body)
            .await
            .with_context(|| format!("cannot create the label {:?}", label.name))?;
        Ok(())
    }

    async fn update_branch(&self, pr: u64, head: &str) -> anyhow::Result<()> {
        let url = format!(
            "{REST_URL}/repos/{}/{}/pulls/{pr}/update-branch",
            self.owner, self.name
        );
        self.send(Method::PUT, &url, &json!({ "expected_head_sha": head }))
            .await
            .with_context(|| format!("cannot update the branch of PR #{pr}"))?;
        Ok(())
    }

    async fn retarget(&self, pr: u64, base: &str) -> anyhow::Result<()> {
        let url = format!("{REST_URL}/repos/{}/{}/pulls/{pr}", self.owner, self.name);
        self.send(Method::PATCH, &url, &json!({ "base": base }))
            .await
            .with_context(|| format!("cannot retarget PR #{pr} to {base}"))?;
        Ok(())
    }

    async fn merge(&self, pr: u64, head: &str, method: MergeMethod) -> anyhow::Result<()> {
        let url = format!(
            "{REST_URL}/repos/{}/{}/pulls/{pr}/merge",
            self.owner, self.name
        );
        let body = json!({ "sha": head, "merge_method": method.as_str() });
        let response = self
            .send(Method::PUT, &url, &body)
            .await
            .with_context(|| format!("cannot merge PR #{pr}"))?;
        let reply: MergeReply = response.json().await?;
        if !reply.merged {
            bail!("GitHub did not merge PR #{pr}: {}", reply.message);
        }
        Ok(())
    }
}

/// GitHub answered with an error status.
#[derive(Debug)]
struct HttpError {
    status: StatusCode,
    message: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GitHub answered {}: {}", self.status, self.message)
    }
}

impl std::error::Error for HttpError {}

/// The `message` of GitHub's JSON error body, else the start of the body: an outage answers
/// with a whole HTML page, which is no reason to show.
fn error_message(body: &str) -> String {
    #[derive(Deserialize)]
    struct ErrorBody {
        message: String,
    }
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(error) => error.message,
        Err(_) if body.trim_start().starts_with('<') => "an HTML page".to_owned(),
        Err(_) => body.trim().chars().take(200).collect(),
    }
}

#[derive(Deserialize)]
struct AssignReply {
    #[serde(default)]
    assignees: Vec<Actor>,
}

/// One query for all open PRs: how far each PR's base branch and its head are apart. The
/// numbers and shas come from GitHub itself, so they are safe to write into the query.
fn compare_query(heads: &BTreeMap<u64, String>) -> String {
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
    query.push_str(" } }");
    query
}

#[derive(Deserialize)]
struct CompareData {
    repository: Option<HashMap<String, Option<CompareNode>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompareNode {
    number: u64,
    base_ref: Option<BaseRef>,
}

#[derive(Deserialize)]
struct BaseRef {
    compare: Option<Comparison>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comparison {
    ahead_by: u32,
    behind_by: u32,
}

impl CompareData {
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

const OPEN_MILESTONES_QUERY: &str = r"
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    milestones(first: 100, states: OPEN, orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes {
        title url
        open: issues(states: OPEN) { totalCount }
        closed: issues(states: CLOSED) { totalCount }
      }
    }
  }
}";

#[derive(Deserialize)]
struct OpenMilestonesData {
    repository: Option<OpenMilestonesRepository>,
}

#[derive(Deserialize)]
struct OpenMilestonesRepository {
    milestones: Nodes<OpenMilestoneNode>,
}

#[derive(Deserialize)]
struct OpenMilestoneNode {
    title: String,
    url: String,
    open: Count,
    closed: Count,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: u32,
}

#[derive(Deserialize)]
struct MergeReply {
    merged: bool,
    #[serde(default)]
    message: String,
}

const LABELS_QUERY: &str = r"
query($owner: String!, $name: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    labels(first: 100, after: $after) { pageInfo { hasNextPage endCursor } nodes { name } }
  }
}";

#[derive(Deserialize)]
struct LabelsData {
    repository: Option<LabelsRepository>,
}

#[derive(Deserialize)]
struct LabelsRepository {
    labels: LabelPage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LabelPage {
    page_info: PageInfo,
    nodes: Vec<Label>,
}

const MILESTONES_QUERY: &str = r"
query($owner: String!, $name: String!, $title: String!) {
  repository(owner: $owner, name: $name) {
    milestones(first: 100, query: $title) { nodes { number title } }
  }
}";

/// The one query per poll. Issue dependencies are GitHub's native ones: GraphQL exposes them
/// as `blockedBy` and `blocking`, so no REST call per issue is needed.
const ISSUES_QUERY: &str = r"
query($owner: String!, $name: String!, $milestone: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    nameWithOwner
    milestone(number: $milestone) {
      title
      issues(first: 50, after: $after, orderBy: {field: CREATED_AT, direction: ASC}) {
        pageInfo { hasNextPage endCursor }
        nodes {
          number title url state body
          author { login }
          assignees(first: 10) { nodes { login } }
          labels(first: 50) { nodes { name } }
          comments(last: 100) { totalCount nodes { author { login } } }
          blockedBy(first: 50) { nodes { number state } }
          blocking(first: 50) { nodes { number state } }
          closedByPullRequestsReferences(first: 10, includeClosedPrs: true) {
            nodes {
              number url state isDraft headRefName headRefOid baseRefName mergeStateStatus
              repository { nameWithOwner }
              author { login }
              reviewThreads(first: 100) { nodes { isResolved } }
              commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
            }
          }
        }
      }
    }
  }
}";

#[derive(Deserialize)]
struct GraphqlReply<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphqlError>,
}

#[derive(Deserialize)]
struct GraphqlError {
    message: String,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
struct MilestonesData {
    repository: Option<MilestonesRepository>,
}

#[derive(Deserialize)]
struct MilestonesRepository {
    milestones: Nodes<MilestoneNode>,
}

#[derive(Deserialize)]
struct MilestoneNode {
    number: u64,
    title: String,
}

#[derive(Deserialize)]
struct IssuesData {
    repository: Option<IssuesRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssuesRepository {
    name_with_owner: String,
    milestone: Option<MilestoneIssues>,
}

#[derive(Deserialize)]
struct MilestoneIssues {
    title: String,
    issues: IssuePage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssuePage {
    page_info: PageInfo,
    nodes: Vec<IssueNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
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
struct Comment {
    author: Option<Actor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comments {
    total_count: u32,
    nodes: Vec<Comment>,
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
struct RelationNode {
    number: u64,
    state: String,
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
    state: String,
    #[serde(default)]
    body: String,
    author: Option<Actor>,
    assignees: Nodes<Actor>,
    labels: Option<Nodes<Label>>,
    comments: Comments,
    blocked_by: Nodes<RelationNode>,
    blocking: Nodes<RelationNode>,
    closed_by_pull_requests_references: Option<Nodes<PullRequestNode>>,
}

impl IssueNode {
    /// `repo` is the repository's name as GitHub spells it. A PR in another repository, such
    /// as a fork's own, can link the issue too; it is not ours to look at.
    fn into_issue(self, milestone: &str, repo: &str) -> Issue {
        Issue {
            number: self.number,
            title: self.title,
            url: self.url,
            body: self.body,
            open: self.state == "OPEN",
            milestone: Some(milestone.to_owned()),
            author: self.author.map(|actor| actor.login),
            assignees: self.assignees.nodes.into_iter().map(|a| a.login).collect(),
            labels: self
                .labels
                .map(|labels| labels.nodes.into_iter().map(|l| l.name).collect())
                .unwrap_or_default(),
            comment_authors: self
                .comments
                .nodes
                .into_iter()
                .map(|comment| {
                    comment
                        .author
                        .map_or_else(|| "ghost".to_owned(), |a| a.login)
                })
                .collect(),
            comment_count: self.comments.total_count,
            blocked_by: self.blocked_by.nodes.into_iter().map(Into::into).collect(),
            blocking: self.blocking.nodes.into_iter().map(Into::into).collect(),
            pull_requests: self
                .closed_by_pull_requests_references
                .map(|prs| {
                    prs.nodes
                        .into_iter()
                        .filter(|pr| pr.repository.name_with_owner == repo)
                        .map(Into::into)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestNode {
    number: u64,
    url: String,
    repository: RepositoryName,
    author: Option<Actor>,
    state: String,
    is_draft: bool,
    head_ref_name: String,
    head_ref_oid: String,
    base_ref_name: String,
    merge_state_status: String,
    review_threads: Nodes<ReviewThread>,
    commits: Nodes<CommitNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryName {
    name_with_owner: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThread {
    is_resolved: bool,
}

#[derive(Deserialize)]
struct CommitNode {
    commit: Commit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    status_check_rollup: Option<Rollup>,
}

#[derive(Deserialize)]
struct Rollup {
    state: String,
}

impl From<PullRequestNode> for PullRequest {
    fn from(node: PullRequestNode) -> Self {
        let resolved = node
            .review_threads
            .nodes
            .iter()
            .filter(|thread| thread.is_resolved)
            .count();
        let unresolved = node.review_threads.nodes.len() - resolved;
        let rollup = node
            .commits
            .nodes
            .into_iter()
            .next()
            .and_then(|commit| commit.commit.status_check_rollup);
        Self {
            number: node.number,
            url: node.url,
            author: node.author.map(|actor| actor.login),
            state: match node.state.as_str() {
                "MERGED" => PrState::Merged,
                "CLOSED" => PrState::Closed,
                _ => PrState::Open,
            },
            draft: node.is_draft,
            head_branch: node.head_ref_name,
            head_commit: node.head_ref_oid,
            base_branch: node.base_ref_name,
            ci: match rollup.as_ref().map(|rollup| rollup.state.as_str()) {
                None => CiStatus::None,
                Some("SUCCESS") => CiStatus::Success,
                Some("FAILURE" | "ERROR") => CiStatus::Failure,
                Some(_) => CiStatus::Pending,
            },
            resolved_threads: u32::try_from(resolved).unwrap_or(u32::MAX),
            unresolved_threads: u32::try_from(unresolved).unwrap_or(u32::MAX),
            merge_state: match node.merge_state_status.as_str() {
                "CLEAN" => MergeState::Clean,
                "BEHIND" => MergeState::Behind,
                "BLOCKED" => MergeState::Blocked,
                "DIRTY" => MergeState::Dirty,
                "DRAFT" => MergeState::Draft,
                "HAS_HOOKS" => MergeState::HasHooks,
                "UNSTABLE" => MergeState::Unstable,
                _ => MergeState::Unknown,
            },
            behind: None,
        }
    }
}

/// An in-memory [`Github`] for tests.
#[cfg(test)]
pub mod fake {
    use super::*;

    /// Serves the issues set per milestone; an unknown milestone is an error, like GitHub's.
    /// Labels added go onto the issue and into [`FakeGithub::labels_added`].
    ///
    /// [`Github::update_branch`] and [`Github::merge`] check the head like GitHub does, then
    /// change the PR: an update makes it a new head with pending CI on a clean merge state,
    /// a merge marks it merged, closes its issue and leaves every other PR into `main` a
    /// commit behind. Each call goes into [`FakeGithub::writes`].
    #[derive(Default)]
    pub struct FakeGithub {
        milestones: Mutex<HashMap<String, Vec<Issue>>>,
        labels_added: Mutex<Vec<(u64, String)>>,
        repo_labels: Mutex<Vec<String>>,
        labels_created: Mutex<Vec<NewLabel>>,
        writes: Mutex<Vec<Write>>,
        merge_error: Mutex<Option<String>>,
        /// How many retargets still fail.
        failing_retargets: Mutex<u32>,
        /// How long a read of a milestone takes.
        read_delay: Mutex<Duration>,
        reads: Mutex<u32>,
        /// Issues the driver assigned, in order.
        assigned: Mutex<Vec<u64>>,
        /// `(issue or PR, text)` of each comment, in order.
        comments: Mutex<Vec<(u64, String)>>,
        /// Comments that were there or that sessions wrote, by issue or PR.
        others: Mutex<Vec<(u64, CommentText)>>,
        comment_error: Mutex<Option<String>>,
    }

    /// A PR write the driver made.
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
    }

    impl FakeGithub {
        pub fn with(milestone: &str, issues: Vec<Issue>) -> Self {
            let fake = Self::default();
            fake.set(milestone, issues);
            fake
        }

        pub fn set(&self, milestone: &str, issues: Vec<Issue>) {
            self.milestones
                .lock()
                .unwrap()
                .insert(milestone.to_owned(), issues);
        }

        /// Changes issue `number` wherever it is, as GitHub would after a session's work.
        pub fn edit(&self, number: u64, change: impl FnOnce(&mut Issue)) {
            let mut milestones = self.milestones.lock().unwrap();
            let issue = milestones
                .values_mut()
                .flat_map(|issues| issues.iter_mut())
                .find(|issue| issue.number == number)
                .unwrap_or_else(|| panic!("the fake has no issue #{number}"));
            change(issue);
        }

        /// The issues the driver assigned, in order.
        pub fn assigned(&self) -> Vec<u64> {
            self.assigned.lock().unwrap().clone()
        }

        /// The comments written, in order.
        pub fn comments(&self) -> Vec<(u64, String)> {
            self.comments.lock().unwrap().clone()
        }

        /// Puts a comment by `author` on an issue or a PR.
        pub fn add_comment(&self, number: u64, author: &str, body: &str) {
            let comment = CommentText {
                author: Some(author.to_owned()),
                body: body.to_owned(),
            };
            self.others.lock().unwrap().push((number, comment));
        }

        /// Makes every comment fail with `error`, or work again.
        pub fn fail_comments(&self, error: Option<&str>) {
            *self.comment_error.lock().unwrap() = error.map(str::to_owned);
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

        /// The PR writes the driver made, in order.
        pub fn writes(&self) -> Vec<Write> {
            self.writes.lock().unwrap().clone()
        }

        /// Makes every merge fail with `error`, as GitHub refusing it.
        pub fn fail_merges(&self, error: &str) {
            *self.merge_error.lock().unwrap() = Some(error.to_owned());
        }

        /// Merges work again after [`Self::fail_merges`].
        pub fn allow_merges(&self) {
            *self.merge_error.lock().unwrap() = None;
        }

        /// Makes the next `count` retargets fail.
        pub fn fail_retargets(&self, count: u32) {
            *self.failing_retargets.lock().unwrap() = count;
        }

        /// How often a milestone was read.
        pub fn reads(&self) -> u32 {
            *self.reads.lock().unwrap()
        }

        /// Makes every read of a milestone take `delay`.
        pub fn slow_reads(&self, delay: Duration) {
            *self.read_delay.lock().unwrap() = delay;
        }

        /// Changes PR `pr` and its issue, checking that its head is `head`.
        fn edit_pr(
            &self,
            pr: u64,
            head: &str,
            change: impl FnOnce(&mut Issue, usize),
        ) -> anyhow::Result<()> {
            let mut milestones = self.milestones.lock().unwrap();
            let (issue, index) = milestones
                .values_mut()
                .flat_map(|issues| issues.iter_mut())
                .find_map(|issue| {
                    let index = issue.pull_requests.iter().position(|p| p.number == pr)?;
                    Some((issue, index))
                })
                .ok_or_else(|| anyhow!("no PR #{pr}"))?;
            let found = &issue.pull_requests[index];
            if found.state != PrState::Open {
                bail!("PR #{pr} is not open");
            }
            if found.head_commit != head {
                bail!("PR #{pr}'s head is {}, not {head}", found.head_commit);
            }
            change(issue, index);
            Ok(())
        }
    }

    impl Github for FakeGithub {
        async fn milestone_issues(&self, milestone: &str) -> anyhow::Result<Vec<Issue>> {
            *self.reads.lock().unwrap() += 1;
            let delay = *self.read_delay.lock().unwrap();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            self.milestones
                .lock()
                .unwrap()
                .get(milestone)
                .cloned()
                .ok_or_else(|| anyhow!("no milestone titled {milestone:?}"))
        }

        async fn milestones(&self) -> anyhow::Result<Vec<MilestoneInfo>> {
            let milestones = self.milestones.lock().unwrap();
            let mut infos: Vec<MilestoneInfo> = milestones
                .iter()
                .map(|(title, issues)| {
                    let open = issues.iter().filter(|issue| issue.open).count();
                    MilestoneInfo {
                        title: title.clone(),
                        url: format!("https://github.com/o/r/milestone/{title}"),
                        open_issues: open as u32,
                        closed_issues: (issues.len() - open) as u32,
                    }
                })
                .collect();
            infos.sort_by(|a, b| a.title.cmp(&b.title));
            Ok(infos)
        }

        async fn assign(&self, issue: u64, login: &str) -> anyhow::Result<()> {
            self.assigned.lock().unwrap().push(issue);
            self.edit(issue, |issue| {
                if !issue.assignees.iter().any(|a| a == login) {
                    issue.assignees.push(login.to_owned());
                }
            });
            Ok(())
        }

        async fn unassign(&self, issue: u64, login: &str) -> anyhow::Result<()> {
            self.edit(issue, |issue| issue.assignees.retain(|a| a != login));
            Ok(())
        }

        async fn remove_label(&self, issue: u64, label: &str) -> anyhow::Result<()> {
            self.edit(issue, |issue| {
                issue.labels.retain(|l| !l.eq_ignore_ascii_case(label));
            });
            Ok(())
        }

        async fn add_label(&self, issue: u64, label: &str) -> anyhow::Result<()> {
            self.labels_added
                .lock()
                .unwrap()
                .push((issue, label.to_owned()));
            self.edit(issue, |issue| {
                if !issue.has_label(label) {
                    issue.labels.push(label.to_owned());
                }
            });
            Ok(())
        }

        async fn comment(&self, number: u64, text: &str) -> anyhow::Result<()> {
            if let Some(error) = self.comment_error.lock().unwrap().clone() {
                bail!("{error}");
            }
            self.comments
                .lock()
                .unwrap()
                .push((number, text.to_owned()));
            Ok(())
        }

        async fn recent_comments(&self, number: u64) -> anyhow::Result<Vec<CommentText>> {
            let on = |&&(other, _): &&(u64, CommentText)| other == number;
            let others = self.others.lock().unwrap();
            Ok(others.iter().filter(on).map(|(_, c)| c.clone()).collect())
        }

        async fn labels(&self) -> anyhow::Result<Vec<String>> {
            Ok(self.repo_labels.lock().unwrap().clone())
        }

        async fn create_label(&self, label: &NewLabel) -> anyhow::Result<()> {
            let mut names = self.repo_labels.lock().unwrap();
            if names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&label.name))
            {
                bail!("label {:?} already exists", label.name);
            }
            names.push(label.name.clone());
            self.labels_created.lock().unwrap().push(label.clone());
            Ok(())
        }

        async fn update_branch(&self, pr: u64, head: &str) -> anyhow::Result<()> {
            self.writes.lock().unwrap().push(Write::UpdateBranch {
                pr,
                head: head.to_owned(),
            });
            self.edit_pr(pr, head, |issue, index| {
                let pr = &mut issue.pull_requests[index];
                pr.head_commit = format!("{}+main", pr.head_commit);
                pr.ci = CiStatus::Pending;
                pr.merge_state = MergeState::Clean;
                pr.behind = Some(0);
            })
        }

        async fn retarget(&self, pr: u64, base: &str) -> anyhow::Result<()> {
            self.writes.lock().unwrap().push(Write::Retarget {
                pr,
                base: base.to_owned(),
            });
            let mut failing = self.failing_retargets.lock().unwrap();
            if *failing > 0 {
                *failing -= 1;
                bail!("GitHub is down");
            }
            let mut milestones = self.milestones.lock().unwrap();
            for found in milestones
                .values_mut()
                .flatten()
                .flat_map(|issue| &mut issue.pull_requests)
                .filter(|found| found.number == pr)
            {
                found.base_branch = base.to_owned();
            }
            Ok(())
        }

        async fn merge(&self, pr: u64, head: &str, method: MergeMethod) -> anyhow::Result<()> {
            self.writes.lock().unwrap().push(Write::Merge {
                pr,
                head: head.to_owned(),
                method,
            });
            if let Some(error) = self.merge_error.lock().unwrap().clone() {
                bail!("{error}");
            }
            self.edit_pr(pr, head, |issue, index| {
                issue.pull_requests[index].state = PrState::Merged;
                issue.open = false;
            })?;
            let mut milestones = self.milestones.lock().unwrap();
            for other in milestones
                .values_mut()
                .flatten()
                .flat_map(|issue| &mut issue.pull_requests)
                .filter(|other| other.state == PrState::Open && other.base_branch == "main")
            {
                other.behind = other.behind.map(|behind| behind + 1);
            }
            Ok(())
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
            blocking: Vec::new(),
            pull_requests: Vec::new(),
        }
    }

    /// An open, green, non-draft PR by `owner` without review threads, mergeable into main.
    pub fn green_pr(number: u64) -> PullRequest {
        PullRequest {
            number,
            url: format!("https://github.com/o/r/pull/{number}"),
            author: Some("owner".to_owned()),
            state: PrState::Open,
            draft: false,
            head_branch: format!("issue/{number}"),
            head_commit: "abc123".to_owned(),
            base_branch: "main".to_owned(),
            ci: CiStatus::Success,
            resolved_threads: 0,
            unresolved_threads: 0,
            merge_state: MergeState::Clean,
            behind: Some(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply shaped like GitHub's answer to [`ISSUES_QUERY`], so the serde types are
    /// checked without the network.
    const REPLY: &str = r#"{"data":{"repository":{"nameWithOwner":"o/r","milestone":{"title":"v0.1","issues":{
      "pageInfo":{"hasNextPage":false,"endCursor":"c1"},
      "nodes":[{
        "number":5,"title":"Take each issue through the steps",
        "url":"https://github.com/o/r/issues/5","state":"OPEN",
        "body":"Branch `feat/issue-steps` · size L",
        "author":{"login":"owner"},
        "assignees":{"nodes":[{"login":"owner"}]},
        "labels":{"nodes":[{"name":"auto-merge"}]},
        "comments":{"totalCount":102,"nodes":[{"author":{"login":"alice"}},{"author":null}]},
        "blockedBy":{"nodes":[{"number":1,"state":"OPEN"},{"number":2,"state":"CLOSED"}]},
        "blocking":{"nodes":[{"number":6,"state":"OPEN"}]},
        "closedByPullRequestsReferences":{"nodes":[{
          "number":9,"url":"https://github.com/o/r/pull/9","state":"OPEN","isDraft":false,
          "headRefName":"issue/5-steps","headRefOid":"deadbeef","baseRefName":"main",
          "author":{"login":"owner"},"repository":{"nameWithOwner":"o/r"},
          "mergeStateStatus":"BEHIND",
          "reviewThreads":{"nodes":[{"isResolved":true},{"isResolved":false}]},
          "commits":{"nodes":[{"commit":{"statusCheckRollup":{"state":"ERROR"}}}]}
        },{
          "number":1,"url":"https://github.com/fork/r/pull/1","state":"OPEN","isDraft":false,
          "headRefName":"mine","headRefOid":"cafe","baseRefName":"main",
          "author":{"login":"fork"},"repository":{"nameWithOwner":"fork/r"},
          "mergeStateStatus":"CLEAN","reviewThreads":{"nodes":[]},"commits":{"nodes":[]}
        }]}
      }]
    }}}}}"#;

    #[test]
    fn a_graphql_reply_maps_to_issues() {
        let reply: GraphqlReply<IssuesData> = serde_json::from_str(REPLY).unwrap();
        let milestone = reply.data.unwrap().repository.unwrap().milestone.unwrap();
        assert!(!milestone.issues.page_info.has_next_page);
        let title = milestone.title;
        let issue = milestone
            .issues
            .nodes
            .into_iter()
            .next()
            .unwrap()
            .into_issue(&title, "o/r");

        assert_eq!(issue.number, 5);
        assert!(issue.open);
        assert_eq!(issue.milestone.as_deref(), Some("v0.1"));
        assert_eq!(issue.author.as_deref(), Some("owner"));
        assert_eq!(issue.assignees, ["owner"]);
        assert!(issue.has_label("Auto-Merge"));
        assert_eq!(issue.comment_authors, ["alice", "ghost"]);
        assert_eq!(issue.comment_count, 102);
        assert!(issue.body.starts_with("Branch `feat/issue-steps`"));
        assert_eq!(
            issue.blocked_by,
            [
                Relation {
                    number: 1,
                    open: true
                },
                Relation {
                    number: 2,
                    open: false
                }
            ]
        );
        assert_eq!(issue.blocking.len(), 1);

        let pr = &issue.pull_requests[0];
        assert_eq!(pr.number, 9);
        assert_eq!(pr.author.as_deref(), Some("owner"));
        assert_eq!(pr.state, PrState::Open);
        assert_eq!(pr.head_branch, "issue/5-steps");
        assert_eq!(pr.head_commit, "deadbeef");
        assert_eq!(pr.base_branch, "main");
        assert_eq!(pr.ci, CiStatus::Failure);
        assert_eq!((pr.resolved_threads, pr.unresolved_threads), (1, 1));
        assert_eq!(pr.merge_state, MergeState::Behind);
    }

    #[test]
    fn the_comparison_covers_every_open_pr_in_one_query() {
        let heads = BTreeMap::from([(6, "b44f".to_owned()), (9, "dead".to_owned())]);
        let query = compare_query(&heads);
        assert!(query.contains(
            r#"pr6: pullRequest(number: 6) { number baseRef { compare(headRef: "b44f") { aheadBy behindBy } } }"#
        ));
        assert!(query.contains("pr9: pullRequest(number: 9)"), "{query}");
        assert_eq!(query.matches('{').count(), query.matches('}').count());
    }

    #[test]
    fn a_comparison_reply_gives_the_commits_behind() {
        // 6 as the sandbox trial saw it; 7 lost its base branch; 8's head is unknown.
        let reply: GraphqlReply<CompareData> = serde_json::from_str(
            r#"{"data":{"repository":{
                "pr5":{"number":5,"baseRef":{"compare":{"aheadBy":1,"behindBy":0}}},
                "pr6":{"number":6,"baseRef":{"compare":{"aheadBy":2,"behindBy":1}}},
                "pr7":{"number":7,"baseRef":null},
                "pr8":{"number":8,"baseRef":{"compare":{"aheadBy":0,"behindBy":0}}},
                "pr10":null}}}"#,
        )
        .unwrap();
        assert_eq!(
            reply.data.unwrap().behind(),
            HashMap::from([(5, 0), (6, 1)])
        );
    }

    #[test]
    fn recent_comments_are_read_from_an_issue_or_a_pr() {
        let read = |json: &str| {
            let reply: GraphqlReply<RecentCommentsData> = serde_json::from_str(json).unwrap();
            reply.data.unwrap().comments()
        };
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
    fn open_milestones_are_read_with_their_counts() {
        let reply: GraphqlReply<OpenMilestonesData> = serde_json::from_str(
            r#"{"data":{"repository":{"milestones":{"nodes":[
                {"title":"trial-1","url":"https://github.com/o/r/milestone/1","open":{"totalCount":2},"closed":{"totalCount":1}}]}}}}"#,
        )
        .unwrap();
        let node = &reply.data.unwrap().repository.unwrap().milestones.nodes[0];
        assert_eq!(
            (
                node.title.as_str(),
                node.open.total_count,
                node.closed.total_count
            ),
            ("trial-1", 2, 1)
        );
    }

    #[test]
    fn an_error_shows_githubs_message_not_its_page() {
        assert_eq!(
            error_message(r#"{"message":"Validation Failed","errors":[]}"#),
            "Validation Failed"
        );
        assert_eq!(
            error_message("<!DOCTYPE html><html>Unicorn!</html>"),
            "an HTML page"
        );
        assert_eq!(error_message(&"x".repeat(500)).len(), 200);
    }

    #[test]
    fn a_labels_page_is_read() {
        let reply: GraphqlReply<LabelsData> = serde_json::from_str(
            r#"{"data":{"repository":{"labels":{
                "pageInfo":{"hasNextPage":true,"endCursor":"c1"},
                "nodes":[{"name":"bug"},{"name":"needs-design"}]}}}}"#,
        )
        .unwrap();
        let page = reply.data.unwrap().repository.unwrap().labels;
        assert!(page.page_info.has_next_page);
        assert_eq!(page.page_info.end_cursor.as_deref(), Some("c1"));
        let names: Vec<String> = page.nodes.into_iter().map(|l| l.name).collect();
        assert_eq!(names, ["bug", "needs-design"]);
    }

    #[test]
    fn graphql_errors_are_read() {
        let reply: GraphqlReply<IssuesData> =
            serde_json::from_str(r#"{"data":null,"errors":[{"message":"boom"}]}"#).unwrap();
        assert_eq!(reply.errors[0].message, "boom");
    }

    #[tokio::test]
    async fn the_fake_serves_issues_per_milestone() {
        use fake::{FakeGithub, issue};
        let github = FakeGithub::with("M1", vec![issue(1, "owner")]);
        assert_eq!(github.milestone_issues("M1").await.unwrap().len(), 1);
        assert!(github.milestone_issues("M2").await.is_err());
    }

    #[tokio::test]
    async fn the_fake_adds_a_label_once_and_records_it() {
        use fake::{FakeGithub, issue};
        let github = FakeGithub::with("M1", vec![issue(1, "owner")]);
        github.add_label(1, "needs-design").await.unwrap();
        github.add_label(1, "needs-design").await.unwrap();
        let issues = github.milestone_issues("M1").await.unwrap();
        assert_eq!(issues[0].labels, ["needs-design"]);
        assert_eq!(github.labels_added().len(), 2);
    }
}
