//! One worktree per issue, and one per milestone's branch, next to the project's checkout: the
//! branch named after the issue, `git worktree add` from its base, then the project's `setup`
//! command through Git Bash under the step timeout. After the issue's PR merges, the worktree and its local branch go,
//! unless they hold work the merged PR does not. For a session that ended without its PR, it says
//! what is on the branch and pushes it. The project's gate command runs in the worktree of a
//! milestone's branch, and what each commit on that branch changed is read in the main checkout.
//!
//! The pipeline depends on the [`Workspace`] trait only. [`GitWorkspace`] is the real one;
//! the pipeline's tests use [`fake::FakeWorkspace`] and never touch a repository.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::process::Command;
use tokio::sync::{Mutex, MutexGuard, watch};

use crate::changes::{ChangeKind, Commit, FileChange, Line};
use crate::github::Issue;
use crate::home;
use crate::model::ProjectSettings;
use crate::runner::{self, CommandEnd, KillSignal, Written};
use crate::{quiet, transcript};

/// Where Git for Windows installs Git Bash.
pub const DEFAULT_GIT_BASH: &str = "C:/Program Files/Git/bin/bash.exe";

/// How long a git command may go without a sign before it is ended: its connection is dead, or
/// it waits for somebody who is not there.
const SILENCE: Duration = Duration::from_secs(5 * 60);
/// The same for `git worktree add`, which says nothing while it writes the files. Those that
/// Git LFS has to fetch first take their time.
const ADD_SILENCE: Duration = Duration::from_secs(30 * 60);
/// It shows its progress, so a large one is not taken for one that hangs. Tidying up the
/// repository would say nothing for a while: the sessions' own git does that.
const FETCH: [&str; 4] = ["fetch", "--progress", "--no-auto-maintenance", "origin"];
/// How long a removal waits until another issue's worktree is made. The driver does nothing else
/// meanwhile, and tries again at the next read.
const REMOVAL_WAITS: Duration = Duration::from_secs(10);
/// How long the driver waits for git to remove a worktree. It goes on by itself after that.
const REMOVED_WITHIN: Duration = Duration::from_secs(10 * 60);

/// The issue's branch: its `Branch` line when it has a usable one, else
/// `issue/<n>-<slug of the title>`.
pub fn branch_name(issue: &Issue) -> String {
    branch_line(&issue.body).unwrap_or_else(|| {
        let slug = slug(&issue.title);
        if slug.is_empty() {
            format!("issue/{}", issue.number)
        } else {
            format!("issue/{}-{slug}", issue.number)
        }
    })
}

/// The branch in a body line like ``Branch `feat/x` · size M``, when it is a plausible
/// branch name.
fn branch_line(body: &str) -> Option<String> {
    body.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Branch `")?;
        let (branch, _) = rest.split_once('`')?;
        valid_branch(branch).then(|| branch.to_owned())
    })
}

/// A conservative subset of git's ref name rules: no spaces or special characters, no
/// `..`, no leading `-` or `/`, no trailing `/` or `.lock`.
fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.starts_with(['-', '/', '.'])
        && !branch.ends_with(['/', '.'])
        && !branch.ends_with(".lock")
}

/// Lowercase words of the title joined by `-`, at most 40 characters.
pub(crate) fn slug(title: &str) -> String {
    let mut slug = String::new();
    for word in title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        let word = word.to_ascii_lowercase();
        if !slug.is_empty() && slug.len() + 1 + word.len() > 40 {
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(&word);
    }
    slug.truncate(40);
    slug
}

/// `<checkout>.worktrees/<branch with / as ->`, beside the checkout.
pub fn worktree_path(checkout: &Path, branch: &str) -> PathBuf {
    worktrees(checkout).join(branch.replace('/', "-"))
}

fn worktrees(checkout: &Path) -> PathBuf {
    let mut folder = checkout.file_name().unwrap_or_default().to_owned();
    folder.push(".worktrees");
    checkout.with_file_name(folder)
}

/// Brings the worktrees along when the checkout moved from `old` to `new`. They stay when the
/// old one is still there, or when the new one has some already. [`mend`] has to follow.
pub async fn follow(old: &Path, new: &Path) -> anyhow::Result<()> {
    let (from, to) = (worktrees(old), worktrees(new));
    if old.exists() || to.exists() || !from.is_dir() {
        return Ok(());
    }
    tokio::fs::rename(&from, &to)
        .await
        .with_context(|| format!("cannot move {} to {}", from.display(), to.display()))
}

/// Repairs the worktrees of a checkout that moved: each has the old place of the checkout, and
/// the checkout has theirs. Until then git works in none of them.
pub async fn mend(checkout: &Path) -> anyhow::Result<()> {
    let Ok(mut folders) = tokio::fs::read_dir(worktrees(checkout)).await else {
        return Ok(());
    };
    let mut lost = Vec::new();
    while let Some(folder) = folders.next_entry().await? {
        let folder = folder.path();
        let Ok(text) = tokio::fs::read_to_string(folder.join(".git")).await else {
            continue;
        };
        if let Some(place) = text.trim().strip_prefix("gitdir: ")
            && !folder.join(place).exists()
        {
            lost.push((text_of(&folder)?.to_owned(), place.to_owned()));
        }
    }
    if lost.is_empty() {
        return Ok(());
    }
    tracing::info!("repairs the worktrees of a checkout that moved: {lost:?}");
    // The submodules come first: a worktree counts as lost until its own link is right again, so
    // the next time goes on with what is cut off here.
    let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let new = git_in(checkout, &common).await?;
    for (worktree, place) in &lost {
        // One that cannot be repaired holds up no other.
        if let Some((old, id)) = place.rsplit_once("/worktrees/")
            && let Err(error) = mend_submodules(checkout, id, old, &new).await
        {
            tracing::warn!(worktree, "cannot repair its submodules: {error:#}");
        }
    }
    let mut args = vec!["worktree", "repair"];
    args.extend(lost.iter().map(|(worktree, _)| worktree.as_str()));
    git_in(checkout, &args).await.map(drop)
}

/// A submodule in a worktree and its repository name each other by relative paths that go
/// through the checkout's folder. `git worktree repair` leaves them as they were. The checkout's
/// `.git` was at `old` and is at `new`, where the worktree is called `id`.
async fn mend_submodules(checkout: &Path, id: &str, old: &str, new: &str) -> anyhow::Result<()> {
    let name = text_of(Path::new(checkout.file_name().unwrap_or_default()))?;
    let own = Path::new(new).join("worktrees").join(id);
    let mut folders = vec![own.join("modules")];
    while let Some(folder) = folders.pop() {
        let Ok(mut entries) = tokio::fs::read_dir(&folder).await else {
            continue;
        };
        while let Some(entry) = entries.next_entry().await? {
            let module = entry.path();
            if !module.join("HEAD").is_file() {
                // One called `libs/zlib` is a folder deeper.
                folders.push(module);
                continue;
            }
            folders.push(module.join("modules"));
            // One made with `--reference` has its objects in the checkout, by their whole path.
            let borrows = module.join("objects/info/alternates");
            if let Ok(text) = tokio::fs::read_to_string(&borrows).await
                && let Some(text) = moved(&text, old, new)
            {
                tokio::fs::write(&borrows, text).await?;
            }
            let config = module.join("config");
            let place = ["config", "--file", text_of(&config)?, "core.worktree"];
            let before = git_in(checkout, &place).await.unwrap_or_default();
            let Some(now) = renamed(&before, ".worktrees/", name) else {
                continue;
            };
            if now != before {
                git_in(checkout, &[&place[..], &[&now]].concat()).await?;
            }
            let link = module.join(&now).join(".git");
            if let Ok(text) = tokio::fs::read_to_string(&link).await
                && let Some(text) = renamed(&text, "/.git/worktrees/", name)
            {
                tokio::fs::write(&link, text).await?;
            }
        }
    }
    Ok(())
}

/// The path with `name` in front of `mark` in place of the folder that is there.
fn renamed(path: &str, mark: &str, name: &str) -> Option<String> {
    let (before, after) = path.split_once(mark)?;
    let (above, _) = before.rsplit_once('/')?;
    Some(format!("{above}/{name}{mark}{after}"))
}

/// The paths, one in each line, with those in the folder `old` now in `new`. `None` when none is.
fn moved(paths: &str, old: &str, new: &str) -> Option<String> {
    let mut any = false;
    let lines = paths.lines().map(|path| {
        let start = path.get(..old.len()).filter(|_| !old.is_empty());
        // Windows takes a path in any case.
        let inside = start.is_some_and(|start| start.eq_ignore_ascii_case(old));
        match path.get(old.len()..) {
            Some(rest) if inside && rest.starts_with('/') => {
                any = true;
                format!("{new}{rest}\n")
            }
            _ => format!("{path}\n"),
        }
    });
    let lines: String = lines.collect();
    any.then_some(lines)
}

/// How preparing a worktree ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prepared {
    /// Ready for the session at this path.
    Ready(PathBuf),
    /// A kill request ended the setup.
    Killed,
}

/// Where and what a run of the project's gate command is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    /// The PR of the round, whose transcripts the output goes to.
    pub pr: u64,
    /// Names the output's file, see [`transcript::gate_log`].
    pub attempt: u32,
    /// The round's branch.
    pub branch: String,
    /// The branch's head on GitHub.
    pub head: String,
    pub command: String,
}

/// How a run of the gate ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateEnd {
    /// The command ended with this code.
    Exited(i32),
    /// It ran past the step timeout.
    TimedOut,
    /// A kill request ended it.
    Killed,
    /// It did not run: the worktree has something that is not on GitHub. One short sentence for
    /// the owner, without a full stop.
    Refused(String),
}

/// How removing a worktree that nobody needs any more ended. The texts are one short sentence
/// for the owner, without a full stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    /// The worktree and its local branch are gone.
    Removed,
    /// There was no worktree for the branch.
    Absent,
    /// The worktree holds work that is nowhere else, so it stays.
    Refused(String),
    /// Git does not remove it, or could not delete all of it. Most likely it will not the next
    /// time either.
    Stuck(String),
}

/// What a session left on a branch and in its worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchState {
    /// How many commits the branch has that its base on GitHub lacks.
    pub ahead: u32,
    /// Its worktree has changes that are not committed, or files git does not know.
    pub dirty: bool,
    /// What else is only here and would not come along with a push of the branch, as one sentence
    /// without a full stop.
    pub stray: Option<String>,
}

/// Makes an issue's worktree ready, and removes it after its PR merged.
pub trait Workspace: Send + Sync + 'static {
    /// Where `branch`'s worktree is, or will be.
    fn path(&self, branch: &str) -> PathBuf;

    /// Whether there is a folder where `branch`'s worktree is.
    fn has_folder(&self, branch: &str) -> bool;

    /// Whether the project's folder is there. It may be renamed, or its drive away for a while.
    fn is_there(&self) -> bool;

    /// Whether the drive is there and has room for another worktree.
    fn has_space(&self) -> bool;

    /// Creates the worktree for `branch` from `base` (`origin/<branch>`) and runs the setup in
    /// it. A worktree that is already there is used as it is: a stopped issue's work stays in
    /// it for the resume. One that was cut off while it was made is made again.
    fn prepare(
        &self,
        issue: u64,
        branch: &str,
        base: &str,
        kill: KillSignal,
    ) -> impl Future<Output = anyhow::Result<Prepared>> + Send;

    /// What is on `branch` and in its worktree, compared with the branch `base` on GitHub.
    fn branch_state(
        &self,
        branch: &str,
        base: &str,
    ) -> impl Future<Output = anyhow::Result<BranchState>> + Send;

    /// Pushes `branch` to the branch of the same name on GitHub. Never forced: when that one has
    /// commits this one lacks, it is an error.
    fn push(
        &self,
        branch: &str,
        kill: KillSignal,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Runs the gate command in the worktree of its branch, which it brings to `gate.head` first.
    /// Its whole output goes to its own file. An error means that it did not run.
    fn run_gate(
        &self,
        gate: &Gate,
        kill: KillSignal,
    ) -> impl Future<Output = anyhow::Result<GateEnd>> + Send;

    /// The commits on the own line of `branch`, a round's, that the branch `default` lacks, as
    /// GitHub has both now, and what each one changed that is not `known`.
    fn commits(
        &self,
        branch: &str,
        default: &str,
        known: &BTreeSet<String>,
        kill: KillSignal,
    ) -> impl Future<Output = anyhow::Result<Line>> + Send;

    /// Removes `branch`'s worktree and deletes the local branch, now that its PR merged with
    /// head commit `merged_head`. Refused when the worktree has uncommitted changes or a
    /// commit the merged head does not contain. An error means that it could not be tried now.
    fn remove(
        &self,
        branch: &str,
        merged_head: &str,
    ) -> impl Future<Output = anyhow::Result<Removal>> + Send;

    /// The same for an issue that closed without a merge. Refused when anything was done on
    /// `branch`: none of the `bases`, which it may have started from, has all of its commits.
    /// The default branch is the first of them.
    fn remove_unused(
        &self,
        branch: &str,
        bases: &[String],
    ) -> impl Future<Output = anyhow::Result<Removal>> + Send;
}

/// The real [`Workspace`]: `git` on `PATH` in the project's checkout, setup through Git Bash.
#[derive(Debug, Clone)]
pub struct GitWorkspace {
    /// The project's main checkout.
    pub checkout: PathBuf,
    /// With the setup command, if the project has one. It may change meanwhile.
    pub settings: watch::Receiver<ProjectSettings>,
    pub git_bash: PathBuf,
    /// The hard timeout of the setup and of the gate.
    pub timeout: Duration,
    /// Where their logs go: `<logs>/<issue>/setup.log`, `<logs>/<pr>/gate-1.log`.
    pub logs: PathBuf,
    /// One `git` command that changes the checkout at a time: issues that start together
    /// would find each other's lock files. Setups run side by side.
    pub changing: Arc<Mutex<()>>,
}

impl GitWorkspace {
    async fn git(&self, args: &[&str]) -> anyhow::Result<String> {
        git_in(&self.checkout, args).await
    }

    async fn has_branch(&self, branch: &str) -> bool {
        let reference = format!("refs/heads/{branch}");
        self.git(&["rev-parse", "--verify", "--quiet", &reference])
            .await
            .is_ok()
    }

    /// The worktree of another branch that has `branch` checked out now: a session made it there
    /// itself. Git takes a branch in one worktree only.
    async fn other_folder(&self, branch: &str) -> Option<PathBuf> {
        let own = worktree_path(&self.checkout, branch);
        if own.exists() {
            return None;
        }
        let list = self.git(&["worktree", "list", "--porcelain"]).await.ok()?;
        let here = format!("branch refs/heads/{branch}");
        let mut worktrees = list.split("\n\n").map(str::lines);
        let mut found = worktrees.find(|lines| lines.clone().any(|line| line == here))?;
        let found = PathBuf::from(found.next()?.strip_prefix("worktree ")?);
        // The owner's own checkout, or a worktree of theirs, is not ours to work in.
        let ours = own.parent()?.canonicalize().ok()?;
        let folder = found.parent()?.canonicalize().ok()?;
        (folder == ours && found.exists()).then_some(found)
    }

    /// Where `branch` is checked out, or would be.
    async fn folder(&self, branch: &str) -> PathBuf {
        let other = self.other_folder(branch).await;
        other.unwrap_or_else(|| worktree_path(&self.checkout, branch))
    }

    /// Waits until no other git changes the checkout. `None` when the owner's Stop comes first.
    async fn turn(&self, kill: &KillSignal) -> Option<MutexGuard<'_, ()>> {
        let mut kill = kill.clone();
        tokio::select! {
            turn = self.changing.lock() => Some(turn),
            () = kill.requested() => None,
        }
    }

    /// Brings `origin` up to date and adds the worktree at `path`.
    async fn make(
        &self,
        path: &Path,
        branch: &str,
        base: &str,
        mark: &Mark,
        kill: &KillSignal,
    ) -> anyhow::Result<()> {
        git_within(&self.checkout, &FETCH, SILENCE, kill.clone()).await?;
        self.allow_long_paths().await;
        mark.set(Unfinished::Add).await?;
        let added = self.add(path, branch, base, kill).await;
        // Git took back what it had made, unless it was cut off.
        if added.as_ref().is_err_and(|error| !was_cut(error)) {
            mark.clear().await?;
        }
        added
    }

    /// A worktree lies deeper than the checkout, so files that fit there may get a path that is
    /// too long for Windows. The setting goes into the checkout's own configuration, where the
    /// sessions' git finds it too: without it, that would take such files for changed.
    async fn allow_long_paths(&self) {
        let key = "core.longpaths";
        if self.git(&["config", "--get", key]).await.is_ok() {
            return;
        }
        if let Err(error) = self.git(&["config", key, "true"]).await {
            tracing::warn!("cannot let git write long paths: {error:#}");
        }
    }

    /// Adds the worktree at `path`, on `branch` as it is or on a new one from `base`.
    async fn add(
        &self,
        path: &Path,
        branch: &str,
        base: &str,
        kill: &KillSignal,
    ) -> anyhow::Result<()> {
        self.forget_deleted(path, branch).await?;
        let place = text_of(path)?;
        let mut args = vec!["worktree", "add"];
        if self.has_branch(branch).await {
            args.extend([place, branch]);
        } else {
            args.extend(["--no-track", "-b", branch, place, base]);
        }
        let added = git_within(&self.checkout, &args, ADD_SILENCE, kill.clone()).await;
        if added.as_ref().is_err_and(|error| !was_cut(error))
            && let Some(old) = self.left_behind(branch).await
        {
            bail!(
                "its files are still in {}, where the project was before: move that folder to {}",
                old.display(),
                path.display()
            );
        }
        added.map(drop)
    }

    /// Git still counts a worktree whose folder somebody deleted, and refuses the new one. Only
    /// that one is taken off its list. `git worktree prune` would do it for every worktree whose
    /// folder is not there now, also for the owner's own: when the project moved with them, or
    /// their drive is away.
    async fn forget_deleted(&self, path: &Path, branch: &str) -> anyhow::Result<()> {
        let list = self.git(&["worktree", "list", "--porcelain"]).await?;
        let on = format!("branch refs/heads/{branch}");
        for block in list.split("\n\n") {
            let first = block.lines().next();
            let Some(place) = first.and_then(|line| line.strip_prefix("worktree ")) else {
                continue;
            };
            let folder = Path::new(place);
            let in_the_way =
                folder.file_name() == path.file_name() || block.lines().any(|line| line == on);
            let is_gone = matches!(folder.try_exists(), Ok(false));
            if in_the_way && is_ours(folder) && is_gone {
                // It says no to a locked one, and so does `git worktree add` then.
                let _ = self.git(&["worktree", "remove", place]).await;
            }
        }
        Ok(())
    }

    /// Where the worktree of `branch` stayed when the checkout moved without it. Git still
    /// counts it, but nothing works in it.
    async fn left_behind(&self, branch: &str) -> Option<PathBuf> {
        let list = self.git(&["worktree", "list", "--porcelain"]).await.ok()?;
        let on = format!("branch refs/heads/{branch}");
        let mut blocks = list.split("\n\n");
        let block = blocks.find(|block| block.lines().any(|line| line == on))?;
        let place = Path::new(block.lines().next()?.strip_prefix("worktree ")?);
        // With this system's separators.
        let place: PathBuf = place.components().collect();
        (place.exists() && !is_worktree(&place).await).then_some(place)
    }

    /// Makes sure that git works in a worktree that is there.
    async fn check(&self, path: &Path) -> anyhow::Result<()> {
        if is_worktree(path).await {
            return Ok(());
        }
        if let Err(error) = mend(&self.checkout).await {
            tracing::warn!("cannot repair the worktrees: {error:#}");
        }
        if !is_worktree(path).await {
            bail!(
                "git does not work in {}: save what you need from that folder and delete it",
                path.display()
            );
        }
        Ok(())
    }

    /// Takes away what a `git worktree add` that was cut off left behind. No session ran in it
    /// yet, but whoever put something of their own there keeps it. The branch stays.
    async fn clear(&self, path: &Path) -> anyhow::Result<()> {
        if holds_work(path).await? {
            bail!(
                "{} was not finished when afterhours ended, and it holds changes: save them \
                 elsewhere and delete the folder",
                path.display()
            );
        }
        if path.exists() {
            tokio::fs::remove_dir_all(path)
                .await
                .with_context(|| format!("cannot delete {}", path.display()))?;
        }
        // Git locks a worktree while it makes it, so it takes the force twice. Not every cut
        // comes after git has noted the worktree.
        let forced = ["worktree", "remove", "--force", "--force", text_of(path)?];
        let _ = self.git(&forced).await;
        Ok(())
    }

    /// Runs the setup, if the project has one.
    async fn set_up(
        &self,
        issue: u64,
        worktree: &Path,
        mark: &Mark,
        kill: KillSignal,
    ) -> anyhow::Result<Prepared> {
        let setup = self.settings.borrow().prepare.clone();
        let prepared = match setup.filter(|line| !line.trim().is_empty()) {
            Some(setup) => {
                mark.set(Unfinished::Setup).await?;
                self.run_setup(&setup, issue, worktree, kill).await?
            }
            None => Prepared::Ready(worktree.to_owned()),
        };
        if matches!(prepared, Prepared::Ready(_)) {
            mark.clear().await?;
        }
        Ok(prepared)
    }

    async fn run_setup(
        &self,
        setup: &str,
        issue: u64,
        worktree: &Path,
        kill: KillSignal,
    ) -> anyhow::Result<Prepared> {
        let command = self.bash(setup, worktree)?;
        let log = self.logs.join(issue.to_string()).join(transcript::SETUP);
        match runner::run_command(command, &log, self.timeout, kill).await? {
            CommandEnd::Exited { code: Some(0), .. } => Ok(Prepared::Ready(worktree.to_owned())),
            CommandEnd::Exited { code, stderr } => bail!(
                "the setup command failed (exit code {}): {}",
                code.map_or_else(|| "none".to_owned(), |code| code.to_string()),
                stderr.trim()
            ),
            CommandEnd::TimedOut => bail!("the setup command ran past the step timeout"),
            CommandEnd::Killed => Ok(Prepared::Killed),
        }
    }

    /// Git Bash with one of the owner's command lines in `worktree`.
    fn bash(&self, line: &str, worktree: &Path) -> anyhow::Result<Command> {
        if !self.git_bash.is_file() {
            bail!(
                "Git Bash is not at {}: install Git for Windows",
                self.git_bash.display()
            );
        }
        let mut command = quiet::command(&self.git_bash);
        command.arg("-c").arg(line).current_dir(worktree);
        Ok(command)
    }

    /// Brings the worktree of `branch` at `path` to `head`, a commit of that branch on GitHub,
    /// without losing anything. Why it cannot, when it holds something else.
    async fn bring_to(
        &self,
        path: &Path,
        branch: &str,
        head: &str,
        kill: &KillSignal,
    ) -> anyhow::Result<Option<String>> {
        let on = git_in(path, &["branch", "--show-current"]).await?;
        if on != branch {
            return Ok(Some("Its worktree is on another branch".to_owned()));
        }
        if let Some(why) = changes(path).await? {
            return Ok(Some(why));
        }
        let at = git_in(path, &["rev-parse", "HEAD"]).await?;
        if at == head {
            return Ok(None);
        }
        git_within(path, &FETCH, SILENCE, kill.clone()).await?;
        let behind = ["merge-base", "--is-ancestor", "HEAD", head];
        if git_in(path, &behind).await.is_err() {
            let why = "Its worktree has commits that are not in the pull request";
            return Ok(Some(why.to_owned()));
        }
        let forward = ["merge", "--ff-only", head];
        git_within(path, &forward, ADD_SILENCE, kill.clone()).await?;
        if path.join(".gitmodules").exists() {
            // The merge leaves them at their old commits.
            let modules = ["submodule", "update", "--recursive"];
            git_within(path, &modules, ADD_SILENCE, kill.clone()).await?;
        }
        changes(path).await
    }
}

/// The file that says how far the making of an issue's worktree is. It is there from before the
/// first step until the worktree is ready, so one that failed, was stopped or was cut off is
/// not taken as ready.
struct Mark {
    file: PathBuf,
    branch: String,
}

/// The step that began and has not finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unfinished {
    /// `git worktree add`: the folder may lack files.
    Add,
    /// The setup command.
    Setup,
}

impl Mark {
    fn text(&self, step: Unfinished) -> String {
        let step = match step {
            Unfinished::Add => "add",
            Unfinished::Setup => "setup",
        };
        format!("{step} {}", self.branch)
    }

    async fn set(&self, step: Unfinished) -> anyhow::Result<()> {
        if let Some(folder) = self.file.parent() {
            tokio::fs::create_dir_all(folder).await?;
        }
        tokio::fs::write(&self.file, self.text(step)).await?;
        Ok(())
    }

    async fn clear(&self) -> anyhow::Result<()> {
        match tokio::fs::remove_file(&self.file).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// What is unfinished for this branch. The issue may have had another one before.
    async fn read(&self) -> Option<Unfinished> {
        let text = tokio::fs::read_to_string(&self.file).await.ok()?;
        let steps = [Unfinished::Add, Unfinished::Setup];
        // Older versions marked the setup only, with an empty file.
        let old = text.is_empty().then_some(Unfinished::Setup);
        let same = |step: &Unfinished| text == self.text(*step);
        steps.into_iter().find(same).or(old)
    }
}

/// Whether the folder is a worktree git works in. Without a `.git` in it, git would answer for
/// a repository in one of the folders above.
async fn is_worktree(path: &Path) -> bool {
    path.join(".git").exists()
        && git_in(path, &["rev-parse", "--verify", "--quiet", "HEAD"])
            .await
            .is_ok()
}

/// Whether afterhours made the worktree, for this checkout or where it was before.
fn is_ours(worktree: &Path) -> bool {
    let above = worktree.parent().and_then(Path::file_name);
    above.is_some_and(|name| name.to_string_lossy().ends_with(".worktrees"))
}

fn is_empty(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_none())
}

/// Whether a half-made worktree has anything git did not put there. Files that are missing yet
/// are none of that, and neither is one that git was still writing.
async fn holds_work(path: &Path) -> anyhow::Result<bool> {
    // Without a HEAD git had not begun to write files.
    if !is_worktree(path).await {
        return Ok(false);
    }
    // Git writes the index last: without it, every file would look new. The lock it holds until
    // then is still there when the PC went off.
    let lock = git_in(path, &["rev-parse", "--git-path", "index.lock"]).await?;
    let _ = tokio::fs::remove_file(path.join(lock)).await;
    git_in(path, &["reset", "--quiet"]).await?;
    let changes = git_in(path, &["status", "--porcelain", "-z"]).await?;
    for change in changes.split('\0').filter(|change| !change.is_empty()) {
        match change.trim_start().split_once(' ') {
            Some(("D", _)) => {}
            Some(("M", file)) if is_begun(path, file).await => {}
            _ => return Ok(true),
        }
    }
    Ok(false)
}

/// Whether the file has nothing but the beginning of what git writes there.
async fn is_begun(worktree: &Path, file: &str) -> bool {
    let whole = format!("HEAD:{file}");
    let command = git_command(worktree, &["cat-file", "--filters", &whole]);
    let whole = runner::output_of(command, SILENCE, KillSignal::never()).await;
    let there = tokio::fs::read(worktree.join(file)).await;
    match (whole, there) {
        (Ok(Written::Exited(whole)), Ok(there)) => {
            whole.status.success() && whole.stdout.starts_with(&there)
        }
        _ => false,
    }
}

fn text_of(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .with_context(|| format!("{} is not valid Unicode", path.display()))
}

/// Why a git command did not do its work.
#[derive(Debug)]
enum GitError {
    /// It ended with an error; `said` is what it wrote about it.
    Failed { command: String, said: String },
    /// afterhours ended it, so what it had begun is still there.
    Cut { command: String, why: String },
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed { command, said } => write!(f, "`git {command}` failed: {said}"),
            Self::Cut { command, why } => write!(f, "`git {command}` {why}"),
        }
    }
}

impl std::error::Error for GitError {}

fn was_cut(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(GitError::Cut { .. }))
}

/// Git in `dir`. Nobody may be there to answer, so neither git nor what it signs in with asks
/// anything, in a window or elsewhere.
fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = quiet::command("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS_REQUIRE", "never");
    command
}

/// Runs `git -C <dir> <args>` and returns its trimmed output; a non-zero exit is an error.
async fn git_in(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    git_within(dir, args, SILENCE, KillSignal::never()).await
}

/// The same, ended when it gives no sign for `silence` or at a kill.
async fn git_within(
    dir: &Path,
    args: &[&str],
    silence: Duration,
    kill: KillSignal,
) -> anyhow::Result<String> {
    let written = runner::output_of(git_command(dir, args), silence, kill)
        .await
        .context(NO_GIT)?;
    let why = match written {
        Written::Exited(output) => return Ok(result_of(args, &output)?),
        Written::Silent => format!(
            "gave no sign for {} minutes",
            silence.as_secs().div_ceil(60)
        ),
        Written::Killed => "was stopped".to_owned(),
    };
    let command = shown(args);
    Err(GitError::Cut { command, why }.into())
}

/// The same, but nothing ends it: neither a Stop nor the end of the project or of afterhours.
async fn git_to_the_end(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let mut command = git_command(dir, args);
    let output = command.stdin(Stdio::null()).output().await;
    Ok(result_of(args, &output.context(NO_GIT)?)?)
}

const NO_GIT: &str = "cannot run git; is it installed and on PATH?";

fn result_of(args: &[&str], output: &Output) -> Result<String, GitError> {
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    Err(GitError::Failed {
        command: shown(args),
        said: said(&String::from_utf8_lossy(&output.stderr)),
    })
}

/// The command as the owner reads it.
fn shown(args: &[&str]) -> String {
    let words: Vec<&str> = args
        .iter()
        .filter(|arg| !arg.starts_with("--"))
        .copied()
        .collect();
    words.join(" ")
}

/// What git wrote about its failure, without its progress.
fn said(stderr: &str) -> String {
    let asks = [
        "terminal prompts disabled",
        "interactivity has been disabled",
        "could not read Username",
        "could not read Password",
        "Authentication failed",
    ];
    if asks.iter().any(|text| stderr.contains(text)) {
        return "Git cannot sign in to GitHub by itself. Run `gh auth setup-git` in a terminal, \
                then let it go on"
            .to_owned();
    }
    let progress = |line: &str| line.contains("% (") || line.ends_with(", done.");
    let lines: Vec<&str> = stderr
        .split(['\n', '\r'])
        .map(str::trim_end)
        .filter(|line| !line.is_empty() && !progress(line))
        .collect();
    lines.join("\n")
}

/// What has to have every commit of a worktree before that goes.
enum Against<'a> {
    /// The head of the PR that merged from its branch.
    Merged(&'a str),
    /// The branches it may have started from: its issue closed without a merge.
    Bases(&'a [String]),
}

impl GitWorkspace {
    /// Why the worktree at `path` has to stay, if it has to.
    async fn needed(&self, path: &Path, against: &Against<'_>) -> anyhow::Result<Option<String>> {
        if let Some(why) = changes(path).await? {
            return Ok(Some(why));
        }
        let head = git_in(path, &["rev-parse", "HEAD"]).await?;
        let extra = match against {
            Against::Merged(merged) => (!self.is_in(path, &head, merged).await?).then(|| {
                "Its branch has commits that the merged pull request does not have".to_owned()
            }),
            Against::Bases(bases) => {
                let main = bases.first().context("no branch to compare with")?;
                let refs = bases
                    .iter()
                    .map(|base| format!("refs/remotes/origin/{base}"));
                let refs: Vec<String> = refs.collect();
                let mut args = vec!["for-each-ref", "--contains", &head];
                args.extend(refs.iter().map(String::as_str));
                git_in(path, &args).await?.is_empty().then(|| {
                    format!("It is closed, and its branch has commits that are not in {main}")
                })
            }
        };
        if extra.is_some() {
            return Ok(extra);
        }
        if path.join(".gitmodules").exists()
            && let Some(why) = only_in_a_submodule(path).await?
        {
            return Ok(Some(why));
        }
        // Once more: a fetch may take minutes, and by force git does not look itself.
        changes(path).await
    }

    /// Whether the merged commit has everything that `head` has.
    async fn is_in(&self, path: &Path, head: &str, merged: &str) -> anyhow::Result<bool> {
        if head == merged {
            return Ok(true);
        }
        // The merged head may be newer (an update-branch on GitHub): fetch it, then the local
        // head must be part of it. GitHub may have deleted the branch on merge, so the head is
        // fetched by its sha when the branches do not bring it.
        self.git(&FETCH).await?;
        let commit = format!("{merged}^{{commit}}");
        if self.git(&["cat-file", "-e", &commit]).await.is_err() {
            let _ = self.git(&["fetch", "origin", merged]).await;
        }
        let contained = git_in(path, &["merge-base", "--is-ancestor", head, merged]).await;
        Ok(contained.is_ok())
    }

    async fn take_away(
        &self,
        path: PathBuf,
        branch: &str,
        against: Against<'_>,
    ) -> anyhow::Result<Removal> {
        // First: when their drive is away, the worktree only seems to be gone as well.
        if !self.is_there() {
            bail!("the project's folder is not there");
        }
        if !path.exists() {
            return Ok(Removal::Absent);
        }
        let turn = Arc::clone(&self.changing).lock_owned();
        let turn = tokio::time::timeout(REMOVAL_WAITS, turn)
            .await
            .context("git still works on another worktree")?;
        if !path.join(".git").exists() {
            // Git took this one away before, but could not delete the whole folder.
            return Ok(match tokio::fs::remove_dir(&path).await {
                Ok(()) => Removal::Removed,
                Err(_) => Removal::Stuck(HALF_GONE.to_owned()),
            });
        }
        match self.needed(&path, &against).await {
            Ok(None) => {}
            Ok(Some(why)) => return Ok(Removal::Refused(why)),
            Err(error) => return stuck(error),
        }
        // From here on it goes on to its end, also when the project closes meanwhile: a
        // worktree with half of its files would look like one with changes.
        let (checkout, branch) = (self.checkout.clone(), branch.to_owned());
        let removing = tokio::spawn(async move {
            let _turn = turn;
            remove_for_good(&checkout, &path, &branch).await
        });
        tokio::time::timeout(REMOVED_WITHIN, removing)
            .await
            .context("git still removes it")??
    }
}

/// Why a worktree has to stay for what is not committed in it, if it has to.
async fn changes(path: &Path) -> anyhow::Result<Option<String>> {
    // The settings of the owner or the project may hide some of it.
    let (modules, new) = ("--ignore-submodules=none", "--untracked-files=normal");
    let status = git_in(path, &["status", "--porcelain", modules, new]).await?;
    let why = "Its worktree has changes that are not committed";
    Ok((!status.is_empty()).then(|| why.to_owned()))
}

/// Why a worktree has to stay for the commits in its submodules, if it has to. Their
/// repositories lie with the worktree's own and go with it.
async fn only_in_a_submodule(path: &Path) -> anyhow::Result<Option<String>> {
    let why = "A submodule in its worktree has commits or stashes that are nowhere else";
    // Those with a commit that is on no branch of their remote, as far as they know.
    let own = "test -z \"$(git rev-list -n 1 HEAD --branches --glob='refs/stash*' --not --remotes)\" \
               || echo \"$toplevel/$sm_path\"";
    let own = ["submodule", "--quiet", "foreach", "--recursive", own];
    let own = git_in(path, &own).await?;
    for module in own.lines().map(Path::new) {
        let stash = "--glob=refs/stash*";
        let beside = ["rev-list", "-n", "1", "--branches", stash];
        let beside = [&beside[..], &["--not", "HEAD", "--remotes"]].concat();
        if !git_in(module, &beside).await?.is_empty() {
            return Ok(Some(why.to_owned()));
        }
        // It is HEAD, which the worktree's own commit names. Whoever pushed that one may have
        // forgotten this one. Or the remote has it on no branch, as it is with many a release.
        // A plain `git fetch` of it would not ask the remote: the commit is here already.
        let head = git_in(module, &["rev-parse", "HEAD"]).await?;
        let tip = format!("--negotiation-tip={head}");
        let ask = ["fetch", "--negotiate-only", &tip, "origin"];
        match git_in(module, &ask).await {
            Ok(there) if there.lines().any(|commit| commit == head) => {}
            Ok(_) => return Ok(Some(why.to_owned())),
            Err(error) => {
                let name = seen_from(path, module);
                tracing::warn!("cannot ask the remote of {}: {error:#}", module.display());
                return Ok(Some(format!(
                    "Git could not find out whether a commit in the submodule {} was pushed",
                    name.display()
                )));
            }
        }
    }
    Ok(None)
}

/// `module` as the owner names it: from the worktree at `path`. Git names a folder by its long
/// name also where `path` has the short one that Windows keeps beside it (`RUNNER~1`), so the two
/// are compared as the file system resolves them when they do not match as they are.
fn seen_from(path: &Path, module: &Path) -> PathBuf {
    if let Ok(name) = module.strip_prefix(path) {
        return name.to_owned();
    }
    let resolved = |path: &Path| path.canonicalize().ok();
    resolved(path)
        .zip(resolved(module))
        .and_then(|(path, module)| Some(module.strip_prefix(path).ok()?.to_owned()))
        .unwrap_or_else(|| module.to_owned())
}

/// What the owner reads when a worktree is gone but not all of its files.
const HALF_GONE: &str = "Not all of its folder could be deleted, a program may still use it";

/// What did not work because of the network or the time is worth another try.
fn stuck(error: anyhow::Error) -> anyhow::Result<Removal> {
    match error.downcast_ref() {
        Some(GitError::Failed { command, said }) if !command.starts_with("fetch") => {
            let said = said.trim_start_matches("fatal: ");
            Ok(Removal::Stuck(format!(
                "Git does not remove its worktree: {said}"
            )))
        }
        _ => Err(error),
    }
}

/// Deletes the links to other folders in `folder`, but nothing of what they lead to.
fn unlink(folder: &Path) -> anyhow::Result<()> {
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        let look = || format!("cannot look into {}", folder.display());
        for entry in std::fs::read_dir(&folder).with_context(look)? {
            let entry = entry.with_context(look)?;
            let kind = entry.file_type().with_context(look)?;
            let place = entry.path();
            if leads_to_a_folder(kind) {
                std::fs::remove_dir(&place)
                    .with_context(|| format!("cannot delete the link {}", place.display()))?;
            } else if kind.is_dir() {
                folders.push(place);
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn leads_to_a_folder(kind: std::fs::FileType) -> bool {
    // Also true for a junction.
    std::os::windows::fs::FileTypeExt::is_symlink_dir(&kind)
}

#[cfg(not(windows))]
fn leads_to_a_folder(_: std::fs::FileType) -> bool {
    false
}

/// Removes a worktree that holds nothing of its own, and its local branch.
async fn remove_for_good(checkout: &Path, path: &Path, branch: &str) -> anyhow::Result<Removal> {
    let head = git_in(path, &["rev-parse", "HEAD"]).await?;
    // Git for Windows takes a junction for a folder and deletes everything in it, wherever that
    // is. A project may share a large folder of the checkout with its worktrees that way. A
    // locked worktree keeps its links: git does not remove that.
    let lock = git_in(path, &["rev-parse", "--git-path", "locked"]).await?;
    if !path.join(lock).exists() {
        let folder = path.to_owned();
        if let Err(error) = tokio::task::spawn_blocking(move || unlink(&folder)).await? {
            return Ok(Removal::Stuck(format!(
                "Its worktree cannot be removed: {error:#}"
            )));
        }
    }
    // By force: without it git removes no worktree with submodules, however clean it is.
    let remove = ["worktree", "remove", "--force", text_of(path)?];
    let removed = git_to_the_end(checkout, &remove).await;
    if path.join(".git").exists()
        && let Err(error) = removed
    {
        return stuck(error);
    }
    // -D: after a squash or rebase merge the branch is not merged as git sees it, but its every
    // commit is in the merged PR. That was checked for what the worktree was at: when it had
    // left its branch, that stays.
    let tip = [
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("refs/heads/{branch}"),
    ];
    if git_in(checkout, &tip).await.is_ok_and(|tip| tip == head)
        && let Err(error) = git_to_the_end(checkout, &["branch", "-D", branch]).await
    {
        tracing::warn!(branch, "cannot delete the local branch: {error:#}");
    }
    match removed {
        Err(error) => {
            tracing::warn!(branch, "cannot delete all of its worktree: {error:#}");
            Ok(Removal::Stuck(HALF_GONE.to_owned()))
        }
        Ok(_) => Ok(Removal::Removed),
    }
}

impl Workspace for GitWorkspace {
    fn path(&self, branch: &str) -> PathBuf {
        worktree_path(&self.checkout, branch)
    }

    fn has_folder(&self, branch: &str) -> bool {
        worktree_path(&self.checkout, branch).exists()
    }

    fn is_there(&self) -> bool {
        self.checkout.is_dir()
    }

    fn has_space(&self) -> bool {
        self.is_there() && home::disk_problem(&self.checkout).is_none()
    }

    async fn prepare(
        &self,
        issue: u64,
        branch: &str,
        base: &str,
        kill: KillSignal,
    ) -> anyhow::Result<Prepared> {
        if let Some(other) = self.other_folder(branch).await {
            return Ok(Prepared::Ready(other));
        }
        let path = worktree_path(&self.checkout, branch);
        let mark = Mark {
            file: self.logs.join(issue.to_string()).join("setup.unfinished"),
            branch: branch.to_owned(),
        };
        match mark.read().await {
            Some(Unfinished::Add) => {
                let Some(_turn) = self.turn(&kill).await else {
                    return Ok(Prepared::Killed);
                };
                self.clear(&path).await?;
            }
            Some(Unfinished::Setup) if path.exists() => {
                self.check(&path).await?;
                return self.set_up(issue, &path, &mark, kill).await;
            }
            // Git takes an empty folder, which an earlier removal may have left.
            None if path.exists() && !is_empty(&path) => {
                self.check(&path).await?;
                return Ok(Prepared::Ready(path));
            }
            _ => {}
        }
        {
            let Some(_turn) = self.turn(&kill).await else {
                return Ok(Prepared::Killed);
            };
            match self.make(&path, branch, base, &mark, &kill).await {
                Err(_) if kill.is_requested() => return Ok(Prepared::Killed),
                made => made?,
            }
        }
        self.set_up(issue, &path, &mark, kill).await
    }

    async fn branch_state(&self, branch: &str, base: &str) -> anyhow::Result<BranchState> {
        let path = self.folder(branch).await;
        let own = format!("refs/heads/{branch}");
        let lacks = format!("^refs/remotes/origin/{base}");
        let ahead = git_in(&path, &["rev-list", "--count", &own, &lacks]).await?;
        // The session may have left the branch.
        let beside = ["rev-list", "-n", "1", "HEAD", "--not", &own];
        let stray = match git_in(&path, &beside).await?.is_empty() {
            false => Some("Its worktree has commits that are not on its branch".to_owned()),
            true if path.join(".gitmodules").exists() => only_in_a_submodule(&path).await?,
            true => None,
        };
        Ok(BranchState {
            ahead: ahead.parse().context("git counts no commits")?,
            dirty: changes(&path).await?.is_some(),
            stray,
        })
    }

    async fn push(&self, branch: &str, kill: KillSignal) -> anyhow::Result<()> {
        let path = self.folder(branch).await;
        // Both sides by their full names: neither a tag nor a setting makes it another branch.
        let same = format!("refs/heads/{branch}:refs/heads/{branch}");
        git_within(
            &path,
            &["push", "--progress", "origin", &same],
            SILENCE,
            kill,
        )
        .await?;
        Ok(())
    }

    async fn run_gate(&self, gate: &Gate, kill: KillSignal) -> anyhow::Result<GateEnd> {
        let path = self.folder(&gate.branch).await;
        {
            let Some(_turn) = self.turn(&kill).await else {
                return Ok(GateEnd::Killed);
            };
            match self.bring_to(&path, &gate.branch, &gate.head, &kill).await {
                Err(_) if kill.is_requested() => return Ok(GateEnd::Killed),
                Ok(Some(why)) => return Ok(GateEnd::Refused(why)),
                brought => brought?,
            };
        }
        let name = transcript::gate_log(gate.attempt);
        let log = self.logs.join(gate.pr.to_string()).join(name);
        // A run that was cut off may have begun it.
        match tokio::fs::remove_file(&log).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("cannot replace {}", log.display()));
            }
            _ => {}
        }
        // Only what goes to stdout is in the log whole.
        let line = format!("exec 2>&1\n{}", gate.command);
        let command = self.bash(&line, &path)?;
        let end = runner::run_command(command, &log, self.timeout, kill).await?;
        Ok(match end {
            CommandEnd::Exited { code, .. } => GateEnd::Exited(code.unwrap_or(-1)),
            CommandEnd::TimedOut => GateEnd::TimedOut,
            CommandEnd::Killed => GateEnd::Killed,
        })
    }

    async fn commits(
        &self,
        branch: &str,
        default: &str,
        known: &BTreeSet<String>,
        kill: KillSignal,
    ) -> anyhow::Result<Line> {
        {
            let _turn = self.turn(&kill).await.context("it was stopped")?;
            git_within(&self.checkout, &FETCH, SILENCE, kill.clone()).await?;
        }
        let git =
            async |args: &[&str]| git_within(&self.checkout, args, SILENCE, kill.clone()).await;
        let main = format!("refs/remotes/origin/{default}");
        let range = format!("{main}..refs/remotes/origin/{branch}");
        let log = [
            "log",
            "--first-parent",
            "--reverse",
            "--no-show-signature",
            "--format=%H %P",
            &range,
            "--",
        ];
        let mut line = Line::default();
        for commit in git(&log).await?.lines() {
            let mut names = commit.split(' ').map(str::to_owned);
            let sha = names.next().unwrap_or_default();
            let parent = names.next().context("a branch without a first commit")?;
            let merged = names.next();
            line.commits.push(sha.clone());
            if known.contains(&sha) {
                continue;
            }
            // Nothing is left of a commit that the default branch has.
            let not_main = format!("^{main}");
            let from_main = match &merged {
                Some(other) => git(&["rev-list", "-n", "1", other, &not_main])
                    .await?
                    .is_empty(),
                None => false,
            };
            let files = match from_main {
                true => Vec::new(),
                false => {
                    let what = ["-r", "-z", "--no-renames", "--raw", "--numstat"];
                    let diff = [&["diff-tree"], &what[..], &[&parent, &sha]].concat();
                    files_of(&git(&diff).await?)?
                }
            };
            line.new.push(Commit { sha, parent, files });
        }
        Ok(line)
    }

    async fn remove(&self, branch: &str, merged_head: &str) -> anyhow::Result<Removal> {
        let path = self.folder(branch).await;
        self.take_away(path, branch, Against::Merged(merged_head))
            .await
    }

    async fn remove_unused(&self, branch: &str, bases: &[String]) -> anyhow::Result<Removal> {
        let path = worktree_path(&self.checkout, branch);
        self.take_away(path, branch, Against::Bases(bases)).await
    }
}

/// What `git diff-tree -z --raw --numstat` prints: every file with its status, then every file
/// with its lines.
fn files_of(diff: &str) -> anyhow::Result<Vec<FileChange>> {
    let mut files: Vec<FileChange> = Vec::new();
    let mut parts = diff.split('\0').filter(|part| !part.is_empty());
    while let Some(part) = parts.next() {
        if let Some(raw) = part.strip_prefix(':') {
            let kind = match raw.rsplit(' ').next() {
                Some("A") => ChangeKind::Added,
                Some("D") => ChangeKind::Deleted,
                _ => ChangeKind::Changed,
            };
            let path = parts.next().context("git names no file")?.to_owned();
            files.push(FileChange {
                path,
                kind,
                lines: None,
            });
            continue;
        }
        let mut lines = part.splitn(3, '\t');
        let (added, removed, path) = (lines.next(), lines.next(), lines.next());
        let path = path.context("git counts no lines")?;
        // It writes `-` for a file without lines.
        let count = |text: Option<&str>| text.and_then(|text| text.parse().ok());
        if let Some(file) = files.iter_mut().find(|file| file.path == path) {
            file.lines = count(added).zip(count(removed));
        }
    }
    Ok(files)
}

/// A [`Workspace`] that only records what it was asked, for the pipeline's tests.
#[cfg(test)]
pub mod fake {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    /// Answers with `<root>/<branch with / as ->`, or the error set with [`Self::failing`].
    /// A prepared branch has a worktree until [`Workspace::remove`] removes it, which it
    /// refuses for the branches set with [`Self::dirty`].
    #[derive(Default)]
    pub struct FakeWorkspace {
        pub root: PathBuf,
        /// Runs at each call of [`Workspace::prepare`], with how many there were.
        pub at_call: Option<Box<dyn Fn(usize) + Send + Sync>>,
        /// Answers each [`Workspace::push`], with how many there were.
        pub at_push: Option<Box<dyn Fn(usize) -> anyhow::Result<()> + Send + Sync>>,
        /// Answers the runs of the gate in order, then all of them with exit code 0.
        gate_ends: Mutex<VecDeque<anyhow::Result<GateEnd>>>,
        /// How many runs of the gate to come go on until a kill.
        endless_gates: Mutex<u32>,
        /// Every run of the gate, also one that was killed.
        gates: Mutex<Vec<Gate>>,
        /// What is on every round's own line.
        commits: Mutex<Vec<Commit>>,
        /// What git says instead of them.
        no_commits: Mutex<Option<String>>,
        /// It says nothing and does not end.
        endless_commits: Mutex<bool>,
        error: Option<String>,
        /// The drive is full.
        full: Mutex<bool>,
        /// The project's folder is not there.
        gone: Mutex<bool>,
        /// How many setups to come go on until a kill.
        endless: Mutex<u32>,
        /// `(issue, branch, base)` per call.
        calls: Mutex<Vec<(u64, String, String)>>,
        /// Branches with a worktree.
        present: Mutex<Vec<String>>,
        /// Branches whose worktree has uncommitted work.
        dirty: Mutex<Vec<String>>,
        /// Branches with commits that no other branch has, once for each commit.
        ahead: Mutex<Vec<String>>,
        /// The branches that were pushed, or should have been.
        pushes: Mutex<Vec<String>>,
        /// What git says instead of removing any worktree.
        stuck: Mutex<Option<String>>,
        /// How many removals of a worktree were tried.
        tries: Mutex<usize>,
        /// `(branch, merged head)` per removal that was not refused or absent.
        removed: Mutex<Vec<(String, String)>>,
    }

    impl FakeWorkspace {
        pub fn new(root: impl Into<PathBuf>) -> Self {
            Self {
                root: root.into(),
                ..Self::default()
            }
        }

        pub fn failing(error: &str) -> Self {
            Self {
                error: Some(error.to_owned()),
                ..Self::default()
            }
        }

        pub fn set_full(&self, full: bool) {
            *self.full.lock().unwrap() = full;
        }

        pub fn set_gone(&self, gone: bool) {
            *self.gone.lock().unwrap() = gone;
        }

        /// From now on whoever asks for space panics.
        pub fn break_it(&self) {
            let poison = || {
                let _full = self.full.lock().unwrap();
                panic!("a bug");
            };
            std::thread::scope(|scope| assert!(scope.spawn(poison).join().is_err()));
        }

        /// Git removes no worktree and says this, until it gets `None`.
        pub fn set_stuck(&self, why: Option<&str>) {
            *self.stuck.lock().unwrap() = why.map(str::to_owned);
        }

        /// How many removals of a worktree were tried.
        pub fn tries(&self) -> usize {
            *self.tries.lock().unwrap()
        }

        /// The session of `branch` committed something.
        pub fn commit(&self, branch: &str) {
            self.ahead.lock().unwrap().push(branch.to_owned());
        }

        /// The branches that were pushed, or should have been, in order.
        pub fn pushes(&self) -> Vec<String> {
            self.pushes.lock().unwrap().clone()
        }

        /// The owner deletes the folder of `branch`'s worktree.
        pub fn delete(&self, branch: &str) {
            self.present.lock().unwrap().retain(|b| b != branch);
        }

        /// The next setup goes on until somebody stops it.
        pub fn never_ready(&self) {
            *self.endless.lock().unwrap() += 1;
        }

        /// The next run of the gate that nothing was said about yet ends like this.
        pub fn gate_ends(&self, end: anyhow::Result<GateEnd>) {
            self.gate_ends.lock().unwrap().push_back(end);
        }

        /// The next run of the gate goes on until somebody stops it.
        pub fn gate_never_ends(&self) {
            *self.endless_gates.lock().unwrap() += 1;
        }

        /// These are the commits on every round's own line from now on.
        pub fn set_commits(&self, commits: Vec<Commit>) {
            *self.commits.lock().unwrap() = commits;
        }

        /// Git cannot name them and says this, until it gets `None`.
        pub fn hide_commits(&self, why: Option<&str>) {
            *self.no_commits.lock().unwrap() = why.map(str::to_owned);
        }

        /// Git hangs while it looks for them.
        pub fn hang_commits(&self) {
            *self.endless_commits.lock().unwrap() = true;
        }

        pub fn gates(&self) -> Vec<Gate> {
            self.gates.lock().unwrap().clone()
        }

        pub fn calls(&self) -> Vec<(u64, String, String)> {
            self.calls.lock().unwrap().clone()
        }

        /// Gives `branch` a worktree, as an earlier run would have left it.
        pub fn with_worktree(self, branch: &str) -> Self {
            self.present.lock().unwrap().push(branch.to_owned());
            self
        }

        /// Gives `branch` uncommitted work, so its removal is refused.
        pub fn dirty(self, branch: &str) -> Self {
            self.dirty.lock().unwrap().push(branch.to_owned());
            self
        }

        /// The owner committed or dropped the work in `branch`'s worktree.
        pub fn clean(&self, branch: &str) {
            self.dirty.lock().unwrap().retain(|dirty| dirty != branch);
        }

        pub fn has_worktree(&self, branch: &str) -> bool {
            self.present.lock().unwrap().iter().any(|b| b == branch)
        }

        pub fn removed(&self) -> Vec<(String, String)> {
            self.removed.lock().unwrap().clone()
        }
    }

    impl Workspace for FakeWorkspace {
        fn path(&self, branch: &str) -> PathBuf {
            self.root.join(branch.replace('/', "-"))
        }

        fn has_folder(&self, branch: &str) -> bool {
            self.has_worktree(branch)
        }

        fn is_there(&self) -> bool {
            !*self.gone.lock().unwrap()
        }

        fn has_space(&self) -> bool {
            !*self.full.lock().unwrap() && self.is_there()
        }

        async fn prepare(
            &self,
            issue: u64,
            branch: &str,
            base: &str,
            mut kill: KillSignal,
        ) -> anyhow::Result<Prepared> {
            let calls = {
                let mut calls = self.calls.lock().unwrap();
                calls.push((issue, branch.to_owned(), base.to_owned()));
                calls.len()
            };
            if let Some(at_call) = &self.at_call {
                at_call(calls);
            }
            if let Some(error) = &self.error {
                bail!("{error}");
            }
            let endless = {
                let mut endless = self.endless.lock().unwrap();
                let now = *endless > 0;
                *endless = endless.saturating_sub(1);
                now
            };
            if endless {
                kill.requested().await;
            }
            if kill.is_requested() {
                return Ok(Prepared::Killed);
            }
            let mut present = self.present.lock().unwrap();
            if !present.iter().any(|b| b == branch) {
                present.push(branch.to_owned());
            }
            Ok(Prepared::Ready(self.path(branch)))
        }

        async fn branch_state(&self, branch: &str, base: &str) -> anyhow::Result<BranchState> {
            assert_ne!(branch, base);
            let of = |all: &Mutex<Vec<String>>| {
                let all = all.lock().unwrap();
                all.iter().filter(|on| *on == branch).count()
            };
            Ok(BranchState {
                ahead: u32::try_from(of(&self.ahead))?,
                dirty: of(&self.dirty) > 0,
                stray: None,
            })
        }

        async fn push(&self, branch: &str, _: KillSignal) -> anyhow::Result<()> {
            let pushes = {
                let mut pushes = self.pushes.lock().unwrap();
                pushes.push(branch.to_owned());
                pushes.len()
            };
            self.at_push
                .as_ref()
                .map_or(Ok(()), |answer| answer(pushes))
        }

        async fn run_gate(&self, gate: &Gate, mut kill: KillSignal) -> anyhow::Result<GateEnd> {
            assert!(self.has_worktree(&gate.branch), "it runs in the worktree");
            self.gates.lock().unwrap().push(gate.clone());
            let endless = {
                let mut endless = self.endless_gates.lock().unwrap();
                let now = *endless > 0;
                *endless = endless.saturating_sub(1);
                now
            };
            if endless {
                kill.requested().await;
            }
            if kill.is_requested() {
                return Ok(GateEnd::Killed);
            }
            let end = self.gate_ends.lock().unwrap().pop_front();
            end.unwrap_or(Ok(GateEnd::Exited(0)))
        }

        async fn commits(
            &self,
            branch: &str,
            default: &str,
            known: &BTreeSet<String>,
            _: KillSignal,
        ) -> anyhow::Result<Line> {
            assert_ne!(branch, default);
            let endless = *self.endless_commits.lock().unwrap();
            if endless {
                std::future::pending::<()>().await;
            }
            if let Some(why) = &*self.no_commits.lock().unwrap() {
                bail!("{why}");
            }
            let commits = self.commits.lock().unwrap().clone();
            let new = commits.iter().filter(|commit| !known.contains(&commit.sha));
            Ok(Line {
                commits: commits.iter().map(|commit| commit.sha.clone()).collect(),
                new: new.cloned().collect(),
            })
        }

        async fn remove(&self, branch: &str, merged_head: &str) -> anyhow::Result<Removal> {
            let mut present = self.present.lock().unwrap();
            let Some(index) = present.iter().position(|b| b == branch) else {
                return Ok(Removal::Absent);
            };
            *self.tries.lock().unwrap() += 1;
            if self.dirty.lock().unwrap().iter().any(|b| b == branch) {
                return Ok(Removal::Refused(
                    "Its worktree has changes that are not committed".to_owned(),
                ));
            }
            if let Some(why) = &*self.stuck.lock().unwrap() {
                return Ok(Removal::Stuck(why.clone()));
            }
            present.remove(index);
            self.removed
                .lock()
                .unwrap()
                .push((branch.to_owned(), merged_head.to_owned()));
            Ok(Removal::Removed)
        }

        async fn remove_unused(&self, branch: &str, bases: &[String]) -> anyhow::Result<Removal> {
            assert!(!bases.is_empty());
            let ahead = self.ahead.lock().unwrap().iter().any(|b| b == branch);
            if ahead && self.has_worktree(branch) {
                return Ok(Removal::Refused("Its branch has commits".to_owned()));
            }
            self.remove(branch, "").await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::fake::issue;

    fn titled(number: u64, title: &str, body: &str) -> Issue {
        let mut issue = issue(number, "owner");
        issue.title = title.to_owned();
        body.clone_into(&mut issue.body);
        issue
    }

    #[test]
    fn the_branch_line_names_the_branch() {
        let issue = titled(
            5,
            "Take each issue through implement, review and CI",
            "Branch `feat/issue-steps` · size L\n\n**Problem:** …",
        );
        assert_eq!(branch_name(&issue), "feat/issue-steps");
    }

    #[test]
    fn without_a_branch_line_the_branch_is_issue_number_and_slug() {
        let issue = titled(
            12,
            "Take each issue through implement, review & CI!",
            "Outline · size M",
        );
        assert_eq!(
            branch_name(&issue),
            "issue/12-take-each-issue-through-implement-review"
        );
        assert_eq!(branch_name(&titled(3, "!!!", "")), "issue/3");
    }

    #[test]
    fn an_unusable_branch_line_falls_back_to_the_slug() {
        for line in [
            "Branch `feat/has space` · size S",
            "Branch `../escape` · size S",
            "Branch `-flag` · size S",
            "Branch `` · size S",
            "Branch `feat/x.lock` · size S",
            "Branch `feat/x",
        ] {
            assert_eq!(
                branch_name(&titled(7, "Fix it", line)),
                "issue/7-fix-it",
                "{line}"
            );
        }
    }

    #[test]
    fn the_worktree_sits_beside_the_checkout() {
        assert_eq!(
            worktree_path(Path::new("C:/Work Space/aegis-engine"), "feat/issue-steps"),
            Path::new("C:/Work Space/aegis-engine.worktrees/feat-issue-steps")
        );
    }

    #[allow(clippy::disallowed_methods)] // The tests have a console.
    fn plain_git() -> std::process::Command {
        std::process::Command::new("git")
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = plain_git()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(status.status.success(), "git {args:?}: {status:?}");
    }

    /// An origin repository with one commit on `main`, cloned to `my checkout` (a path with
    /// a space, as on the owner's PC).
    fn clone_of_origin(root: &Path) -> PathBuf {
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join("README.md"), "hello\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "first"]);
        let checkout = root.join("my checkout");
        git(
            root,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        checkout
    }

    fn settings(setup: Option<&str>) -> watch::Receiver<ProjectSettings> {
        let prepare = setup.map(str::to_owned);
        let settings = ProjectSettings {
            prepare,
            ..ProjectSettings::default()
        };
        watch::channel(settings).1
    }

    fn workspace(checkout: PathBuf, logs: &Path, setup: Option<&str>) -> GitWorkspace {
        GitWorkspace {
            checkout,
            settings: settings(setup),
            git_bash: PathBuf::from(DEFAULT_GIT_BASH),
            timeout: Duration::from_secs(120),
            logs: logs.to_owned(),
            changing: Arc::default(),
        }
    }

    #[tokio::test]
    async fn a_worktree_is_added_from_the_base_and_reused() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);

        let prepared = workspace
            .prepare(5, "feat/issue-steps", "origin/main", KillSignal::never())
            .await
            .unwrap();
        let expected = root
            .path()
            .join("my checkout.worktrees")
            .join("feat-issue-steps");
        assert_eq!(prepared, Prepared::Ready(expected.clone()));
        assert!(expected.join("README.md").is_file());

        // A second prepare, as for a resumed issue, uses the worktree as it is.
        std::fs::write(expected.join("work.txt"), "in progress").unwrap();
        let again = workspace
            .prepare(5, "feat/issue-steps", "origin/main", KillSignal::never())
            .await
            .unwrap();
        assert_eq!(again, Prepared::Ready(expected.clone()));
        assert!(expected.join("work.txt").is_file());

        // With the worktree gone but the branch kept, the branch is checked out again.
        git(
            &checkout,
            &["worktree", "remove", "--force", expected.to_str().unwrap()],
        );
        let readded = workspace
            .prepare(5, "feat/issue-steps", "origin/main", KillSignal::never())
            .await
            .unwrap();
        assert_eq!(readded, Prepared::Ready(expected));
    }

    /// Makes the worktree for issue 5 on `feat/x` and leaves it as if the app had ended in the
    /// middle of `git worktree add`: some files are missing, the index is not written, and git
    /// still holds its locks.
    async fn cut_off_add(root: &Path, workspace: &GitWorkspace) -> PathBuf {
        let origin = root.join("origin");
        std::fs::write(origin.join("second.txt"), "more\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "second"]);
        let path = made(workspace).await;
        std::fs::remove_file(path.join("second.txt")).unwrap();
        let own = workspace.checkout.join(".git/worktrees/feat-x");
        std::fs::rename(own.join("index"), own.join("index.lock")).unwrap();
        std::fs::write(own.join("locked"), "initializing").unwrap();
        std::fs::create_dir_all(root.join("5")).unwrap();
        std::fs::write(root.join("5/setup.unfinished"), "add feat/x").unwrap();
        path
    }

    /// The worktree of issue 5 on `feat/x`.
    async fn made(workspace: &GitWorkspace) -> PathBuf {
        let prepared = workspace
            .prepare(5, "feat/x", "origin/main", KillSignal::never())
            .await
            .unwrap();
        let Prepared::Ready(path) = prepared else {
            panic!("killed")
        };
        path
    }

    #[tokio::test]
    async fn a_worktree_that_was_cut_off_is_made_again() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let path = cut_off_add(root.path(), &workspace).await;

        assert_eq!(made(&workspace).await, path);
        assert!(path.join("second.txt").is_file());
        git(&path, &["diff", "--exit-code", "HEAD"]);
        let mark = root.path().join("5/setup.unfinished");
        assert!(!mark.exists(), "it is ready now");

        // The cut can come before git made the folder, or wrote anything into it.
        for half_made in [false, true] {
            git(
                &workspace.checkout,
                &["worktree", "remove", "--force", path.to_str().unwrap()],
            );
            if half_made {
                std::fs::create_dir_all(&path).unwrap();
            }
            std::fs::write(&mark, "add feat/x").unwrap();
            assert_eq!(made(&workspace).await, path);
            assert!(path.join("second.txt").is_file());
        }
    }

    #[tokio::test]
    async fn a_file_git_was_cut_off_in_is_nobodys_work() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let path = cut_off_add(root.path(), &workspace).await;
        std::fs::write(path.join("README.md"), "hel").unwrap();
        assert_eq!(made(&workspace).await, path);
        git(&path, &["diff", "--exit-code", "HEAD"]);

        std::fs::write(path.join("README.md"), "help").unwrap();
        std::fs::write(root.path().join("5/setup.unfinished"), "add feat/x").unwrap();
        let again = workspace.prepare(5, "feat/x", "origin/main", KillSignal::never());
        let error = again.await.unwrap_err();
        assert!(error.to_string().contains("holds changes"), "{error:#}");
    }

    /// The next commit on `main` has six files that take git a second each to write, as those
    /// of a large repository with Git LFS do.
    fn with_slow_files(root: &Path, checkout: &Path) {
        let origin = root.join("origin");
        std::fs::write(origin.join(".gitattributes"), "*.bin filter=slow\n").unwrap();
        for file in 0..6 {
            std::fs::write(origin.join(format!("{file}.bin")), "large\n").unwrap();
        }
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "large files"]);
        git(checkout, &["config", "filter.slow.smudge", "sleep 1; cat"]);
    }

    async fn until_there(file: &Path) {
        let there = async {
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let there = tokio::time::timeout(Duration::from_secs(300), there).await;
        assert!(there.is_ok(), "{} never came", file.display());
    }

    #[tokio::test]
    async fn a_worktree_cut_off_by_a_close_ends_with_it_and_is_made_again() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        with_slow_files(root.path(), &checkout);
        let first = workspace(checkout, root.path(), None);
        let next = first.clone();
        let path = first.path("feat/x");
        let preparing = tokio::spawn(async move {
            let kill = KillSignal::never();
            first.prepare(5, "feat/x", "origin/main", kill).await
        });
        until_there(&path.join("1.bin")).await;
        // The driver ends its tasks when the project closes.
        preparing.abort();
        assert!(preparing.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let count = || std::fs::read_dir(&path).unwrap().count();
        let at_the_end = count();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(count(), at_the_end, "git went on by itself");

        assert_eq!(made(&next).await, path);
        assert!(path.join("5.bin").is_file());
        git(&path, &["diff", "--exit-code", "HEAD"]);
    }

    #[tokio::test]
    async fn a_worktree_whose_making_was_stopped_is_made_again() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        with_slow_files(root.path(), &checkout);
        let workspace = workspace(checkout, root.path(), None);
        let path = workspace.path("feat/x");
        let switch = runner::KillSwitch::default();
        let stopped = async {
            until_there(&path.join("1.bin")).await;
            switch.kill();
        };
        let making = workspace.prepare(5, "feat/x", "origin/main", switch.signal());
        let (made_it, ()) = tokio::join!(making, stopped);
        assert_eq!(made_it.unwrap(), Prepared::Killed);
        assert!(!path.join("5.bin").exists());

        assert_eq!(made(&workspace).await, path);
        assert!(path.join("5.bin").is_file());
        git(&path, &["diff", "--exit-code", "HEAD"]);
    }

    /// From now on `origin` takes very long to answer, like a connection that is dead.
    fn hang(checkout: &Path) {
        let answer = "sleep 600; git-upload-pack";
        git(checkout, &["config", "remote.origin.uploadpack", answer]);
    }

    #[tokio::test]
    async fn a_git_that_hangs_ends_at_a_stop() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        hang(&checkout);
        let workspace = workspace(checkout, root.path(), None);
        let switch = runner::KillSwitch::default();
        // The second one waits for the first one's git.
        let first = workspace.prepare(5, "feat/x", "origin/main", switch.signal());
        let second = workspace.prepare(6, "feat/y", "origin/main", switch.signal());
        let stopped = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            switch.kill();
        };
        let all = async { tokio::join!(first, second, stopped) };
        let (first, second, ()) = tokio::time::timeout(Duration::from_secs(120), all)
            .await
            .expect("the stop does not end it");
        assert_eq!(first.unwrap(), Prepared::Killed);
        assert_eq!(second.unwrap(), Prepared::Killed);
        assert!(workspace.changing.try_lock().is_ok(), "others can go on");
    }

    #[tokio::test]
    async fn a_git_that_gives_no_sign_is_ended() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        hang(&checkout);
        let silence = Duration::from_secs(2);
        let fetch = git_within(&checkout, &FETCH, silence, KillSignal::never());
        let ended = tokio::time::timeout(Duration::from_secs(120), fetch).await;
        let error = ended.expect("nothing ends it").unwrap_err();
        assert!(was_cut(&error));
        let text = error.to_string();
        assert!(
            text.starts_with("`git fetch origin` gave no sign"),
            "{text}"
        );
    }

    #[test]
    fn what_git_says_is_told_without_its_progress() {
        let stderr = "remote: Counting objects:  50% (1/2)\rremote: Counting objects: 100% (2/2), \
                      done.\nReceiving objects: 100% (2/2), 20 bytes, done.\n\
                      fatal: the remote end hung up unexpectedly\n";
        assert_eq!(said(stderr), "fatal: the remote end hung up unexpectedly");
    }

    #[test]
    fn a_git_that_cannot_sign_in_says_what_helps() {
        for stderr in [
            "fatal: could not read Username for 'https://github.com': terminal prompts disabled\n",
            "fatal: Cannot prompt because user interactivity has been disabled.\n",
            "remote: Invalid username or token.\nfatal: Authentication failed for 'https://x/'\n",
        ] {
            assert!(said(stderr).contains("`gh auth setup-git`"), "{stderr}");
        }
    }

    #[tokio::test]
    async fn a_worktree_takes_files_whose_path_is_too_long_for_windows() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let origin = root.path().join("origin");
        // More than the 260 characters Windows takes by itself.
        let folder = "a-folder-with-a-long-name-".repeat(3);
        let long = format!("{folder}/{folder}/{folder}/{folder}/file.txt");
        let blob = rev_parse(&origin, "HEAD:README.md");
        let entry = format!("100644,{blob},{long}");
        git(&origin, &["update-index", "--add", "--cacheinfo", &entry]);
        git(&origin, &["commit", "-q", "-m", "a long path"]);

        let workspace = workspace(checkout.clone(), root.path(), None);
        let path = made(&workspace).await;
        let status = git_in(&path, &["status", "--porcelain"]).await.unwrap();
        assert_eq!(status, "", "the sessions' git finds nothing changed");
        let head = rev_parse(&path, "HEAD");
        let removal = workspace.remove("feat/x", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
        assert!(!path.exists());

        // Whoever has set it already keeps it.
        git(&checkout, &["config", "core.longpaths", "false"]);
        workspace.allow_long_paths().await;
        let value = git_in(&checkout, &["config", "core.longpaths"]).await;
        assert_eq!(value.unwrap(), "false");
    }

    #[tokio::test]
    async fn the_worktrees_go_with_a_checkout_that_moves() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Über uns");
        std::fs::create_dir_all(&folder).unwrap();
        let checkout = clone_of_origin(&folder);
        let old = made(&workspace(checkout.clone(), root.path(), None)).await;
        std::fs::write(old.join("work.txt"), "in progress").unwrap();
        let moved = folder.join("renamed");
        // The project was only opened from another copy: nothing moves.
        follow(&checkout, &moved).await.unwrap();
        assert!(old.exists());

        std::fs::rename(&checkout, &moved).unwrap();
        follow(&checkout, &moved).await.unwrap();
        mend(&moved).await.unwrap();
        let path = made(&workspace(moved.clone(), root.path(), None)).await;
        assert_eq!(path, worktree_path(&moved, "feat/x"));
        let status = git_in(&path, &["status", "--porcelain"]).await.unwrap();
        assert_eq!(status, "?? work.txt", "its work goes on");
    }

    #[tokio::test]
    async fn a_worktree_works_after_the_folder_above_moved() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("repos");
        std::fs::create_dir_all(&folder).unwrap();
        let checkout = clone_of_origin(&folder);
        let old = made(&workspace(checkout, root.path(), None)).await;
        std::fs::write(old.join("work.txt"), "in progress").unwrap();
        let moved = root.path().join("moved");
        std::fs::rename(&folder, &moved).unwrap();

        let path = made(&workspace(moved.join("my checkout"), root.path(), None)).await;
        let status = git_in(&path, &["status", "--porcelain"]).await.unwrap();
        assert_eq!(status, "?? work.txt");
    }

    #[tokio::test]
    async fn a_worktree_that_stayed_behind_is_named() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let old = made(&workspace(checkout.clone(), root.path(), None)).await;
        let moved = root.path().join("moved");
        std::fs::rename(&checkout, &moved).unwrap();
        let after = workspace(moved.clone(), root.path(), None);
        let again = after.prepare(5, "feat/x", "origin/main", KillSignal::never());
        let error = again.await.unwrap_err().to_string();
        let to = worktree_path(&moved, "feat/x");
        // Git names the old folder by its long name, also where the temporary folder has a short
        // one (`RUNNER~1` on GitHub's runners).
        let known = old.canonicalize().unwrap();
        let known = known.to_str().unwrap().trim_start_matches(r"\\?\");
        assert!(error.contains(known), "{error}");
        assert!(error.contains(to.to_str().unwrap()), "{error}");

        // The owner does as it says.
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::rename(&old, &to).unwrap();
        assert_eq!(made(&after).await, to);
        git(&to, &["diff", "--exit-code", "HEAD"]);
    }

    #[tokio::test]
    async fn a_folder_git_does_not_work_in_is_not_ready() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let path = workspace.path("feat/x");
        // An empty one is as good as none.
        std::fs::create_dir_all(&path).unwrap();
        assert_eq!(made(&workspace).await, path);

        std::fs::remove_file(path.join(".git")).unwrap();
        let again = workspace.prepare(5, "feat/x", "origin/main", KillSignal::never());
        let error = again.await.unwrap_err().to_string();
        assert!(error.contains("git does not work in"), "{error}");
        assert!(path.join("README.md").is_file(), "nothing is deleted");
    }

    #[tokio::test]
    async fn a_worktree_that_was_cut_off_keeps_what_somebody_put_there() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let path = cut_off_add(root.path(), &workspace).await;
        std::fs::write(path.join("notes.txt"), "mine").unwrap();

        let error = workspace
            .prepare(5, "feat/x", "origin/main", KillSignal::never())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("holds changes"), "{error:#}");
        assert!(path.join("notes.txt").is_file());
    }

    #[tokio::test]
    async fn a_mark_for_another_branch_of_the_issue_says_nothing() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let path = made(&workspace).await;
        std::fs::write(path.join("work.txt"), "in progress").unwrap();
        std::fs::create_dir_all(root.path().join("5")).unwrap();
        std::fs::write(root.path().join("5/setup.unfinished"), "add feat/other").unwrap();
        assert_eq!(made(&workspace).await, path);
        assert!(path.join("work.txt").is_file());
    }

    #[test]
    fn a_checkout_that_is_gone_takes_no_worktree() {
        let root = tempfile::tempdir().unwrap();
        let there = workspace(root.path().to_owned(), root.path(), None);
        assert!(there.is_there() && there.has_space());
        let gone = workspace(root.path().join("gone"), root.path(), None);
        assert!(!gone.is_there() && !gone.has_space());
    }

    #[tokio::test]
    async fn an_unknown_base_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let error = workspace
            .prepare(5, "feat/x", "origin/nope", KillSignal::never())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("worktree add"), "{error:#}");
        assert!(!root.path().join("5/setup.unfinished").exists());
    }

    fn rev_parse(dir: &Path, rev: &str) -> String {
        let output = plain_git()
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", rev])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// A worktree for `branch` with one commit, pushed to origin as the PR's head; returns the
    /// worktree's path and the pushed head.
    async fn pushed_worktree(workspace: &GitWorkspace, branch: &str) -> (PathBuf, String) {
        let Prepared::Ready(path) = workspace
            .prepare(6, branch, "origin/main", KillSignal::never())
            .await
            .unwrap()
        else {
            panic!("killed")
        };
        std::fs::write(
            path.join("work.txt"),
            "done
",
        )
        .unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "work"]);
        git(&path, &["push", "-q", "origin", branch]);
        let head = rev_parse(&path, "HEAD");
        (path, head)
    }

    fn gate_on(head: &str, command: &str) -> Gate {
        Gate {
            pr: 50,
            attempt: 1,
            branch: "milestone/m1".to_owned(),
            head: head.to_owned(),
            command: command.to_owned(),
        }
    }

    #[tokio::test]
    async fn the_gate_runs_in_the_worktree_and_all_it_writes_is_in_its_log() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let (_, head) = pushed_worktree(&workspace, "milestone/m1").await;
        let run = async |command: &str| {
            let gate = gate_on(&head, command);
            workspace.run_gate(&gate, KillSignal::never()).await
        };
        // More than the tail of stderr that a session's end has.
        let loud = "cat work.txt; for i in $(seq 1 2000); do echo \"line $i\" >&2; done; exit 3";
        assert_eq!(run(loud).await.unwrap(), GateEnd::Exited(3));
        let log = root.path().join("50/gate-1.log");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.starts_with("done"), "{text}");
        assert!(text.contains("line 1\n") && text.ends_with("line 2000\n"));
        // The same run again after a restart begins its log anew.
        assert_eq!(run("echo again").await.unwrap(), GateEnd::Exited(0));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "again\n");
    }

    #[tokio::test]
    async fn the_gate_runs_on_the_head_that_github_has() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let (path, first) = pushed_worktree(&workspace, "milestone/m1").await;
        // GitHub brings the branch up to date.
        let other = root.path().join("other");
        let from = root.path().join("origin");
        let clone = ["clone", "-q", "-b", "milestone/m1"];
        let places = [from.to_str().unwrap(), other.to_str().unwrap()];
        git(root.path(), &[&clone[..], &places].concat());
        std::fs::write(other.join("newer.txt"), "newer\n").unwrap();
        git(&other, &["add", "."]);
        git(&other, &["commit", "-q", "-m", "newer"]);
        git(&other, &["push", "-q", "origin", "milestone/m1"]);
        let head = rev_parse(&other, "HEAD");
        let run = async |head: &str| {
            let gate = gate_on(head, "test -f newer.txt");
            let end = workspace.run_gate(&gate, KillSignal::never()).await;
            end.unwrap()
        };
        assert_eq!(run(&first).await, GateEnd::Exited(1));

        // What is only here stays, and nothing runs beside it.
        std::fs::write(path.join("notes.txt"), "mine").unwrap();
        let refused = |why: &str| GateEnd::Refused(why.to_owned());
        let changes = "Its worktree has changes that are not committed";
        assert_eq!(run(&head).await, refused(changes));
        assert_eq!(rev_parse(&path, "HEAD"), first);
        std::fs::remove_file(path.join("notes.txt")).unwrap();

        assert_eq!(run(&head).await, GateEnd::Exited(0));
        assert_eq!(rev_parse(&path, "HEAD"), head);

        std::fs::write(path.join("work.txt"), "more\n").unwrap();
        git(&path, &["commit", "-q", "-a", "-m", "never pushed"]);
        let commits = "Its worktree has commits that are not in the pull request";
        assert_eq!(run(&head).await, refused(commits));
        git(&path, &["checkout", "-q", "--detach", &head]);
        let branch = "Its worktree is on another branch";
        assert_eq!(run(&head).await, refused(branch));
    }

    #[tokio::test]
    async fn a_gate_that_goes_on_ends_at_its_timeout_or_at_a_stop() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let mut workspace = workspace(checkout, root.path(), None);
        let (path, head) = pushed_worktree(&workspace, "milestone/m1").await;
        // Git Bash and the process it starts both go.
        let gate = gate_on(&head, "touch ../began; (sleep 5; touch ../late) & sleep 60");
        let began = path.with_file_name("began");
        let switch = runner::KillSwitch::default();
        let stopped = async {
            until_there(&began).await;
            switch.kill();
        };
        let (end, ()) = tokio::join!(workspace.run_gate(&gate, switch.signal()), stopped);
        assert_eq!(end.unwrap(), GateEnd::Killed);
        workspace.timeout = Duration::from_secs(2);
        let end = workspace.run_gate(&gate, KillSignal::never()).await;
        assert_eq!(end.unwrap(), GateEnd::TimedOut);
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!path.with_file_name("late").exists());
    }

    /// Commits all there is in `dir` and returns the commit.
    fn commit_all(dir: &Path, message: &str) -> String {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", message]);
        rev_parse(dir, "HEAD")
    }

    #[tokio::test]
    async fn the_commits_of_a_round_say_what_they_changed() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        // Sessions push to it; here it is worked in itself.
        let origin = root.path().join("origin");
        let write = |file: &str, text: &[u8]| std::fs::write(origin.join(file), text).unwrap();
        let merge = |message: &str, branch: &str| {
            git(&origin, &["merge", "-q", "--no-ff", "-m", message, branch]);
            rev_parse(&origin, "HEAD")
        };
        write("old name.txt", b"1\n2\n3\n");
        write("gone.txt", b"1\n2\n");
        write("a.png", b"\0one");
        let before = commit_all(&origin, "what was there");
        git(&origin, &["checkout", "-q", "-b", "milestone/m1"]);
        git(&origin, &["checkout", "-q", "-b", "issue/7"]);
        write("n\u{e4}w.txt", b"1\n");
        write("a.png", b"\0two");
        commit_all(&origin, "work");
        std::fs::remove_file(origin.join("gone.txt")).unwrap();
        commit_all(&origin, "more work");
        git(&origin, &["checkout", "-q", "milestone/m1"]);
        let landed = merge("land", "issue/7");
        git(&origin, &["checkout", "-q", "main"]);
        write("README.md", b"main went on\n");
        commit_all(&origin, "elsewhere");
        git(&origin, &["checkout", "-q", "milestone/m1"]);
        let caught_up = merge("catch up", "main");
        std::fs::rename(origin.join("old name.txt"), origin.join("moved.txt")).unwrap();
        write("n\u{e4}w.txt", b"2\n3\n");
        let own = commit_all(&origin, "own work");

        let read = async |known: &BTreeSet<String>| {
            let never = KillSignal::never();
            let line = workspace.commits("milestone/m1", "main", known, never);
            line.await.unwrap()
        };
        let nothing = BTreeSet::new();
        let line = read(&nothing).await;
        assert_eq!(line.commits, [&*landed, &caught_up, &own]);
        let file = |path: &str, kind, lines| FileChange {
            path: path.to_owned(),
            kind,
            lines,
        };
        let commit = |sha: &str, parent: &str, files| Commit {
            sha: sha.to_owned(),
            parent: parent.to_owned(),
            files,
        };
        let of_issue = vec![
            file("a.png", ChangeKind::Changed, None),
            file("gone.txt", ChangeKind::Deleted, Some((0, 2))),
            file("n\u{e4}w.txt", ChangeKind::Added, Some((1, 0))),
        ];
        let of_own_work = vec![
            file("moved.txt", ChangeKind::Added, Some((3, 0))),
            file("n\u{e4}w.txt", ChangeKind::Changed, Some((2, 1))),
            file("old name.txt", ChangeKind::Deleted, Some((0, 3))),
        ];
        let all = [
            commit(&landed, &before, of_issue),
            commit(&caught_up, &landed, Vec::new()),
            commit(&own, &caught_up, of_own_work),
        ];
        assert_eq!(line.new, all);

        // Only what is new is read.
        let known = line.commits.iter().take(2).cloned().collect();
        assert_eq!(read(&known).await.new, all[2..]);
        // What the default branch has is no longer the round's.
        git(&origin, &["checkout", "-q", "main"]);
        merge("merge", "milestone/m1");
        assert_eq!(read(&nothing).await, Line::default());

        let missing = workspace.commits("milestone/m2", "main", &nothing, KillSignal::never());
        assert!(missing.await.is_err());
        let busy = workspace.changing.lock().await;
        let stop = runner::KillSwitch::default();
        stop.kill();
        let stopped = workspace.commits("milestone/m1", "main", &nothing, stop.signal());
        assert!(stopped.await.is_err());
        drop(busy);
    }

    fn has_local_branch(checkout: &Path, branch: &str) -> bool {
        plain_git()
            .arg("-C")
            .arg(checkout)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .output()
            .unwrap()
            .status
            .success()
    }

    #[tokio::test]
    async fn a_merged_prs_worktree_and_branch_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, head) = pushed_worktree(&workspace, "feat/merged").await;

        assert_eq!(
            workspace.remove("feat/merged", &head).await.unwrap(),
            Removal::Removed
        );
        assert!(!path.exists());
        assert!(!has_local_branch(&checkout, "feat/merged"));
        assert_eq!(
            workspace.remove("feat/merged", &head).await.unwrap(),
            Removal::Absent
        );
    }

    #[tokio::test]
    async fn a_branch_that_a_session_made_itself_stays_in_the_worktree_it_made_it_in() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, _) = pushed_worktree(&workspace, "issue/6").await;
        git(&path, &["checkout", "-q", "-b", "fix/better"]);
        let prepared = workspace
            .prepare(6, "fix/better", "origin/fix/better", KillSignal::never())
            .await
            .unwrap();
        let Prepared::Ready(found) = prepared else {
            panic!("{prepared:?}")
        };
        assert_eq!(found.canonicalize().unwrap(), path.canonicalize().unwrap());

        // Not where the owner has it checked out.
        git(&checkout, &["checkout", "-q", "-b", "mine"]);
        let taken = workspace.prepare(7, "mine", "origin/main", KillSignal::never());
        assert!(taken.await.is_err());

        let head = rev_parse(&path, "HEAD");
        let removal = workspace.remove("fix/better", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_worktree_behind_the_merged_head_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, _) = pushed_worktree(&workspace, "feat/updated").await;
        // GitHub's update-branch adds a commit on origin that the worktree does not have.
        let other = root.path().join("other");
        git(
            root.path(),
            &[
                "clone",
                "-q",
                "-b",
                "feat/updated",
                root.path().join("origin").to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        std::fs::write(
            other.join("main.txt"),
            "from main
",
        )
        .unwrap();
        git(&other, &["add", "."]);
        git(&other, &["commit", "-q", "-m", "merge main"]);
        git(&other, &["push", "-q", "origin", "feat/updated"]);
        let merged_head = rev_parse(&other, "HEAD");
        // GitHub deletes the branch on merge; the head stays fetchable by its sha.
        let origin = root.path().join("origin");
        git(
            &origin,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        git(&origin, &["update-ref", "refs/pull/1/head", &merged_head]);
        git(&origin, &["branch", "-D", "feat/updated"]);

        assert_eq!(
            workspace
                .remove("feat/updated", &merged_head)
                .await
                .unwrap(),
            Removal::Removed
        );
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_dirty_worktree_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, head) = pushed_worktree(&workspace, "feat/dirty").await;
        std::fs::write(
            path.join("notes.txt"),
            "not committed
",
        )
        .unwrap();

        let removal = workspace.remove("feat/dirty", &head).await.unwrap();
        assert_eq!(
            removal,
            Removal::Refused("Its worktree has changes that are not committed".to_owned())
        );
        assert!(path.join("notes.txt").is_file());
        assert!(has_local_branch(&checkout, "feat/dirty"));
    }

    #[tokio::test]
    async fn a_worktree_with_unpushed_commits_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, head) = pushed_worktree(&workspace, "feat/ahead").await;
        std::fs::write(
            path.join("more.txt"),
            "later
",
        )
        .unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "not pushed"]);

        let removal = workspace.remove("feat/ahead", &head).await.unwrap();
        assert!(
            matches!(&removal, Removal::Refused(why) if why.contains("commits")),
            "{removal:?}"
        );
        assert!(path.is_dir());
        assert!(has_local_branch(&checkout, "feat/ahead"));
    }

    #[tokio::test]
    async fn what_a_session_left_is_counted_and_pushed() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let never = KillSignal::never;
        let prepared = workspace.prepare(6, "feat/left", "origin/main", never());
        assert!(matches!(prepared.await.unwrap(), Prepared::Ready(_)));
        let path = workspace.path("feat/left");
        let state = async || workspace.branch_state("feat/left", "main").await.unwrap();
        let left = |ahead, dirty| BranchState {
            ahead,
            dirty,
            stray: None,
        };
        assert_eq!(state().await, left(0, false));

        std::fs::write(path.join("work.txt"), "new\n").unwrap();
        assert_eq!(state().await, left(0, true), "git does not know the file");
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "work"]);
        assert_eq!(state().await, left(1, false));

        workspace.push("feat/left", never()).await.unwrap();
        let origin = root.path().join("origin");
        let head = rev_parse(&path, "HEAD");
        assert_eq!(rev_parse(&origin, "refs/heads/feat/left"), head);
        // It may be done twice: the answer to the first may have got lost.
        workspace.push("feat/left", never()).await.unwrap();

        // Never forced: what is on GitHub and not here stays there.
        git(&path, &["commit", "-q", "--amend", "-m", "other"]);
        let error = workspace.push("feat/left", never()).await.unwrap_err();
        assert!(format!("{error:#}").contains("rejected"), "{error:#}");
        assert_eq!(rev_parse(&origin, "refs/heads/feat/left"), head);

        // What it committed beside its branch would not come along.
        git(&path, &["checkout", "-q", "--detach"]);
        git(&path, &["commit", "-q", "--allow-empty", "-m", "beside"]);
        let beside = state().await;
        assert_eq!((beside.ahead, beside.dirty), (1, false));
        assert!(beside.stray.unwrap().contains("not on its branch"));

        assert!(workspace.branch_state("feat/left", "gone").await.is_err());
    }

    #[tokio::test]
    async fn a_submodule_commit_that_is_only_here_is_told_with_the_branch() {
        let root = tempfile::tempdir().unwrap();
        let (workspace, path, _) = with_submodule(root.path()).await;
        let state = async || workspace.branch_state("feat/merged", "main").await.unwrap();
        assert_eq!(state().await.stray, None);
        let lib = path.join("lib");
        std::fs::write(lib.join("b.txt"), "b\n").unwrap();
        git(&lib, &["add", "."]);
        git(&lib, &["commit", "-q", "-m", "only here"]);
        git(&path, &["commit", "-q", "-a", "-m", "names it"]);
        let state = state().await;
        assert!(!state.dirty && state.ahead > 0, "{state:?}");
        assert!(state.stray.unwrap().contains("submodule"));
    }

    /// A worktree on `feat/merged` whose submodule is there, pushed as the PR's head.
    async fn with_submodule(root: &Path) -> (GitWorkspace, PathBuf, String) {
        let lib = root.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        git(&lib, &["init", "-q", "-b", "main"]);
        std::fs::write(lib.join("a.txt"), "a\n").unwrap();
        git(&lib, &["add", "."]);
        git(&lib, &["commit", "-q", "-m", "lib"]);
        let checkout = clone_of_origin(root);
        let origin = root.join("origin");
        let allow = ["-c", "protocol.file.allow=always", "submodule"];
        let add = ["add", "-q", lib.to_str().unwrap(), "lib"];
        git(&origin, &[&allow[..], &add[..]].concat());
        git(&origin, &["commit", "-q", "-m", "submodule"]);
        let workspace = workspace(checkout, root, None);
        let (path, head) = pushed_worktree(&workspace, "feat/merged").await;
        let init = ["update", "-q", "--init"];
        git(&path, &[&allow[..], &init[..]].concat());
        assert!(path.join("lib/a.txt").is_file());
        (workspace, path, head)
    }

    #[tokio::test]
    async fn a_merged_worktree_with_a_submodule_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let (workspace, path, head) = with_submodule(root.path()).await;
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
        assert!(!path.exists());
        assert!(!has_local_branch(&workspace.checkout, "feat/merged"));
    }

    #[tokio::test]
    async fn a_submodule_works_after_the_checkout_moved() {
        let root = tempfile::tempdir().unwrap();
        let (before, _, head) = with_submodule(root.path()).await;
        let moved = root.path().join("renamed");
        std::fs::rename(&before.checkout, &moved).unwrap();
        follow(&before.checkout, &moved).await.unwrap();
        // One that is beyond repair holds up no other.
        let broken = worktree_path(&moved, "feat/broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(".git"), "gitdir: C:/nowhere\n").unwrap();
        assert!(mend(&moved).await.is_err());
        let after = workspace(moved, root.path(), None);
        let path = after.path("feat/merged");
        std::fs::write(path.join("lib/a.txt"), "changed\n").unwrap();
        let status = git_in(&path, &["status", "--porcelain"]).await.unwrap();
        assert_eq!(status, "M lib");
        git(&path.join("lib"), &["checkout", "-q", "a.txt"]);
        let removal = after.remove("feat/merged", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
    }

    #[tokio::test]
    async fn a_submodule_with_work_of_its_own_keeps_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (workspace, path, head) = with_submodule(root.path()).await;
        let lib = path.join("lib");
        // A commit on a branch of the submodule that nothing names.
        git(&lib, &["checkout", "-q", "-b", "try"]);
        std::fs::write(lib.join("b.txt"), "b\n").unwrap();
        git(&lib, &["add", "."]);
        git(&lib, &["commit", "-q", "-m", "tried"]);
        git(&lib, &["checkout", "-q", "--detach", "HEAD~1"]);
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert!(
            matches!(&removal, Removal::Refused(why) if why.contains("submodule")),
            "{removal:?}"
        );
        assert!(lib.join("a.txt").is_file());

        // The project's settings do not hide a change in it either.
        git(&lib, &["branch", "-D", "try"]);
        git(&path, &["config", "submodule.lib.ignore", "all"]);
        std::fs::write(lib.join("a.txt"), "changed\n").unwrap();
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert!(matches!(removal, Removal::Refused(_)), "{removal:?}");
    }

    #[tokio::test]
    async fn a_worktree_git_does_not_remove_says_why() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, head) = pushed_worktree(&workspace, "feat/locked").await;
        git(&checkout, &["worktree", "lock", path.to_str().unwrap()]);
        let removal = workspace.remove("feat/locked", &head).await.unwrap();
        assert!(
            matches!(&removal, Removal::Stuck(why) if why.contains("cannot remove a locked")),
            "{removal:?}"
        );
        assert!(path.join("work.txt").is_file());
        assert!(has_local_branch(&checkout, "feat/locked"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_worktree_a_program_still_uses_goes_when_the_program_is_done() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, head) = pushed_worktree(&workspace, "feat/used").await;
        let mut options = std::fs::OpenOptions::new();
        let options = options.read(true).share_mode(FILE_SHARE_READ);
        let used = options.open(path.join("work.txt")).unwrap();
        for _ in 0..2 {
            let removal = workspace.remove("feat/used", &head).await.unwrap();
            assert_eq!(removal, Removal::Stuck(HALF_GONE.to_owned()));
        }
        assert!(!has_local_branch(&checkout, "feat/used"));
        drop(used);
        // What is left is not git's any more, so the owner deletes the files.
        std::fs::remove_file(path.join("work.txt")).unwrap();
        let removal = workspace.remove("feat/used", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_removal_waits_only_a_while_for_the_git_of_another_issue() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let (path, head) = pushed_worktree(&workspace, "feat/merged").await;
        let adding = workspace.changing.lock().await;
        tokio::time::pause();
        let began = tokio::time::Instant::now();
        assert!(workspace.remove("feat/merged", &head).await.is_err());
        assert!(began.elapsed() < Duration::from_secs(60));
        tokio::time::resume();
        assert!(path.exists());
        drop(adding);
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
    }

    #[tokio::test]
    async fn a_removal_that_began_goes_on_when_the_project_closes() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, _) = pushed_worktree(&workspace, "feat/merged").await;
        // Git needs a moment for these.
        for file in 0..2000 {
            std::fs::write(path.join(format!("{file}.txt")), "x").unwrap();
        }
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "many"]);
        let head = rev_parse(&path, "HEAD");
        let removing = tokio::spawn({
            let workspace = workspace.clone();
            async move { workspace.remove("feat/merged", &head).await }
        });
        let begun = async {
            while std::fs::read_dir(&path).map_or(0, Iterator::count) > 1990 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let begun = tokio::time::timeout(Duration::from_secs(300), begun).await;
        assert!(begun.is_ok(), "it never began");
        removing.abort();
        // Whoever comes next waits until it is over.
        let _turn = workspace.changing.lock().await;
        assert!(!path.exists());
        assert!(!has_local_branch(&checkout, "feat/merged"));
    }

    #[tokio::test]
    async fn a_worktree_with_nothing_done_in_it_goes_without_a_merge() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let origin = root.path().join("origin");
        git(&origin, &["checkout", "-q", "-b", "milestone/m1"]);
        std::fs::write(origin.join("landed.txt"), "from #4\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "landed"]);
        let kill = KillSignal::never();
        let prepared = workspace.prepare(5, "feat/x", "origin/milestone/m1", kill);
        let path = workspace.path("feat/x");
        assert_eq!(prepared.await.unwrap(), Prepared::Ready(path.clone()));
        let main = ["main".to_owned()];
        let bases = [&main[..], &["milestone/m1".to_owned()]].concat();

        std::fs::write(path.join("work.txt"), "begun\n").unwrap();
        let dirty = workspace.remove_unused("feat/x", &bases).await.unwrap();
        assert!(
            matches!(&dirty, Removal::Refused(why) if why.contains("not committed")),
            "{dirty:?}"
        );
        std::fs::remove_file(path.join("work.txt")).unwrap();
        // As far as `main` goes, #4's commit may be this issue's own.
        let ahead = workspace.remove_unused("feat/x", &main).await.unwrap();
        let why = "It is closed, and its branch has commits that are not in main";
        assert_eq!(ahead, Removal::Refused(why.to_owned()));
        assert!(path.exists());

        let removal = workspace.remove_unused("feat/x", &bases).await.unwrap();
        assert_eq!(removal, Removal::Removed);
        assert!(!path.exists());
        assert!(!has_local_branch(&checkout, "feat/x"));
    }

    #[tokio::test]
    async fn a_worktree_with_commits_stays_without_a_merge() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout, root.path(), None);
        let (path, _) = pushed_worktree(&workspace, "feat/x").await;
        let main = ["main".to_owned()];
        let removal = workspace.remove_unused("feat/x", &main).await.unwrap();
        assert!(matches!(removal, Removal::Refused(_)), "{removal:?}");
        assert!(path.exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn the_setup_runs_through_git_bash_in_the_worktree() {
        if !Path::new(DEFAULT_GIT_BASH).is_file() {
            eprintln!("Git Bash is not installed; skipped");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let ok = workspace(
            checkout.clone(),
            root.path(),
            Some("echo ran > setup-ran.txt"),
        );
        let Prepared::Ready(path) = ok
            .prepare(5, "feat/setup", "origin/main", KillSignal::never())
            .await
            .unwrap()
        else {
            panic!("killed")
        };
        assert!(path.join("setup-ran.txt").is_file());

        let failing = workspace(
            checkout.clone(),
            root.path(),
            Some("echo broken >&2; exit 3"),
        );
        let error = failing
            .prepare(6, "feat/broken", "origin/main", KillSignal::never())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("exit code 3") && error.contains("broken"),
            "{error}"
        );

        // The worktree is there now, but not ready: the next try sets it up.
        let fixed = workspace(checkout, root.path(), Some("echo again >> setup-ran.txt"));
        for _ in 0..2 {
            let prepared = fixed
                .prepare(6, "feat/broken", "origin/main", KillSignal::never())
                .await
                .unwrap();
            let Prepared::Ready(path) = prepared else {
                panic!("killed")
            };
            let ran = std::fs::read_to_string(path.join("setup-ran.txt")).unwrap();
            assert_eq!(ran.lines().count(), 1, "once it went through, never again");
        }
    }

    /// Git ends a removal at a junction by emptying the folder it leads to. A project's command
    /// may have made one, to share a large folder with the checkout.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_removal_leaves_what_a_junction_leads_to() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        std::fs::write(checkout.join(".git/info/exclude"), "node_modules\n").unwrap();
        let shared = checkout.join("node_modules/pkg/index.js");
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::write(&shared, "the owner's").unwrap();
        let link = "mkdir web && cd web && MSYS_NO_PATHCONV=1 \
                    cmd /c mklink /J node_modules '..\\..\\..\\my checkout\\node_modules'";
        let workspace = workspace(checkout.clone(), root.path(), Some(link));
        let (path, head) = pushed_worktree(&workspace, "feat/merged").await;
        let linked = path.join("web/node_modules/pkg/index.js");
        assert!(linked.is_file());

        // One that git does not remove stays as it is.
        git(&checkout, &["worktree", "lock", path.to_str().unwrap()]);
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert!(matches!(removal, Removal::Stuck(_)), "{removal:?}");
        assert!(linked.is_file());

        git(&checkout, &["worktree", "unlock", path.to_str().unwrap()]);
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
        assert!(!path.exists());
        assert!(shared.is_file(), "it is outside the worktree");
    }

    /// Its PR names the commit, but only the project's own repository was pushed.
    #[tokio::test]
    async fn a_submodule_commit_that_was_not_pushed_keeps_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (workspace, path, _) = with_submodule(&root.path().join("Über uns")).await;
        let lib = path.join("lib");
        std::fs::write(lib.join("b.txt"), "b\n").unwrap();
        git(&lib, &["add", "."]);
        git(&lib, &["commit", "-q", "-m", "only here"]);
        git(&path, &["add", "lib"]);
        git(&path, &["commit", "-q", "-m", "use it"]);
        git(&path, &["push", "-q", "origin", "feat/merged"]);
        let head = rev_parse(&path, "HEAD");
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        let why = "A submodule in its worktree has commits or stashes that are nowhere else";
        assert_eq!(removal, Removal::Refused(why.to_owned()));

        // Nobody knows while its remote does not answer.
        let url = git_in(&lib, &["remote", "get-url", "origin"]).await;
        git(&lib, &["remote", "set-url", "origin", "../gone"]);
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        let why = "Git could not find out whether a commit in the submodule lib was pushed";
        assert_eq!(removal, Removal::Refused(why.to_owned()));
        git(&lib, &["remote", "set-url", "origin", &url.unwrap()]);

        // The remote may have it on no branch, as with a release.
        git(&lib, &["push", "-q", "origin", "HEAD:refs/tags/v1"]);
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_stash_in_a_submodule_keeps_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (workspace, path, head) = with_submodule(root.path()).await;
        let lib = path.join("lib");
        std::fs::write(lib.join("a.txt"), "tried\n").unwrap();
        git(&lib, &["stash", "-q"]);
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert!(
            matches!(&removal, Removal::Refused(why) if why.contains("submodule")),
            "{removal:?}"
        );
        git(&lib, &["stash", "drop", "-q"]);
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
    }

    /// `git submodule update --reference` leaves the objects in the checkout.
    #[tokio::test]
    async fn a_submodule_that_borrows_from_the_checkout_works_after_it_moved() {
        let root = tempfile::tempdir().unwrap();
        let (before, path, _) = with_submodule(root.path()).await;
        let allow = ["-c", "protocol.file.allow=always", "submodule"];
        git(&before.checkout, &["checkout", "-q", "feat/merged^0"]);
        let init = ["update", "-q", "--init"];
        git(&before.checkout, &[&allow[..], &init[..]].concat());
        git(&path, &["submodule", "deinit", "-q", "-f", "lib"]);
        let own = ".git/worktrees/feat-merged/modules/lib";
        std::fs::remove_dir_all(before.checkout.join(own)).unwrap();
        let store = before.checkout.join(".git/modules/lib");
        let store = store.to_str().unwrap().replace('\\', "/");
        // Git copies the objects from a plain path instead of borrowing them.
        let lib = root.path().join("lib").to_str().unwrap().replace('\\', "/");
        let url = format!("file:///{lib}");
        git(&path, &["config", "submodule.lib.url", &url]);
        let borrow = ["update", "-q", "--init", "--reference", &store, "lib"];
        git(&path, &[&allow[..], &borrow[..]].concat());

        let moved = root.path().join("renamed");
        std::fs::rename(&before.checkout, &moved).unwrap();
        follow(&before.checkout, &moved).await.unwrap();
        mend(&moved).await.unwrap();
        assert!(moved.join(own).join("objects/info/alternates").is_file());
        let path = worktree_path(&moved, "feat/merged");
        let status = git_in(&path, &["status", "--porcelain"]).await;
        assert_eq!(status.unwrap(), "");
    }

    #[tokio::test]
    async fn a_repair_that_was_cut_off_goes_on_the_next_time() {
        let root = tempfile::tempdir().unwrap();
        let (before, _, _) = with_submodule(root.path()).await;
        let moved = root.path().join("renamed");
        std::fs::rename(&before.checkout, &moved).unwrap();
        follow(&before.checkout, &moved).await.unwrap();
        let path = worktree_path(&moved, "feat/merged");
        let mending = tokio::spawn({
            let moved = moved.clone();
            async move { mend(&moved).await }
        });
        // Opening a project takes only so long, so it may end here.
        let repaired = async {
            let link = || std::fs::read_to_string(path.join(".git")).unwrap();
            while !link().contains("/renamed/.git/") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let repaired = tokio::time::timeout(Duration::from_secs(300), repaired).await;
        assert!(repaired.is_ok(), "it never came to the worktree");
        mending.abort();
        let _ = mending.await;

        mend(&moved).await.unwrap();
        let status = git_in(&path, &["status", "--porcelain"]).await;
        assert_eq!(status.unwrap(), "");
    }

    #[test]
    fn only_paths_in_the_folder_that_moved_change() {
        let paths = "C:/a b/.git/modules/x/objects\nC:/a b/.github/objects\nD:/other\n";
        assert_eq!(
            moved(paths, "c:/A b/.git", "C:/new/.git").unwrap(),
            "C:/new/.git/modules/x/objects\nC:/a b/.github/objects\nD:/other\n"
        );
        assert_eq!(moved("/ü/objects\n", "C:", "D:"), None);
        assert_eq!(moved("/other\n", "", "D:"), None);
    }

    /// The folder is away as well, but it comes back with its drive.
    #[tokio::test]
    async fn a_worktree_whose_drive_is_away_is_not_absent() {
        let root = tempfile::tempdir().unwrap();
        let (drive, away) = (root.path().join("drive"), root.path().join("away"));
        let checkout = clone_of_origin(&drive);
        let workspace = workspace(checkout, root.path(), None);
        let (_, head) = pushed_worktree(&workspace, "feat/merged").await;
        std::fs::rename(&drive, &away).unwrap();
        let removal = workspace.remove("feat/merged", &head).await;
        assert!(removal.is_err(), "{removal:?}");

        std::fs::rename(&away, &drive).unwrap();
        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        assert_eq!(removal, Removal::Removed);
    }

    /// The owner has worktrees inside the checkout, as Claude Code makes them. They move along
    /// with it, and `git worktree repair` brings them back unless git was told to forget them.
    #[tokio::test]
    async fn the_owners_own_worktrees_are_not_forgotten_after_a_move() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let inside = ".claude/worktrees/mine";
        git(&checkout, &["worktree", "add", "-q", "--detach", inside]);
        let theirs = checkout.join(inside);
        git(&theirs, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        let commit = rev_parse(&theirs, "HEAD");

        let moved = root.path().join("renamed");
        std::fs::rename(&checkout, &moved).unwrap();
        follow(&checkout, &moved).await.unwrap();
        mend(&moved).await.unwrap();
        made(&workspace(moved.clone(), root.path(), None)).await;
        git(&moved, &["worktree", "repair", inside]);
        assert_eq!(rev_parse(&moved.join(inside), "HEAD"), commit);
    }

    #[tokio::test]
    async fn a_worktree_whose_folder_was_deleted_is_made_again() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let before = workspace(checkout.clone(), root.path(), None);
        let path = made(&before).await;
        std::fs::remove_dir_all(&path).unwrap();
        assert_eq!(made(&before).await, path);
        // With the folder above it.
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(made(&before).await, path);
        // A session took its branch to another one's folder.
        git(&path, &["checkout", "-q", "--detach"]);
        let other = before.prepare(6, "feat/y", "origin/main", KillSignal::never());
        assert!(matches!(other.await, Ok(Prepared::Ready(_))));
        let other = before.path("feat/y");
        git(&other, &["checkout", "-q", "feat/x"]);
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::remove_dir_all(&other).unwrap();
        assert_eq!(made(&before).await, path);

        // And one that the project left behind when it moved.
        let moved = root.path().join("moved");
        std::fs::rename(&checkout, &moved).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        let after = workspace(moved.clone(), root.path(), None);
        assert_eq!(made(&after).await, worktree_path(&moved, "feat/x"));
    }

    /// The owner saves a file there while the removal still asks GitHub.
    #[tokio::test]
    async fn what_comes_into_a_worktree_during_the_fetch_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let checkout = clone_of_origin(root.path());
        let workspace = workspace(checkout.clone(), root.path(), None);
        let (path, _) = pushed_worktree(&workspace, "feat/merged").await;
        // The merged head is newer, as after GitHub's update of the branch.
        let origin = root.path().join("origin");
        git(&origin, &["checkout", "-q", "feat/merged"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "update"]);
        let head = rev_parse(&origin, "HEAD");
        let notes = path.join("notes.txt");
        let place = notes.to_str().unwrap().replace('\\', "/");
        let answer = format!("echo idea > '{place}'; git-upload-pack");
        git(&checkout, &["config", "remote.origin.uploadpack", &answer]);

        let removal = workspace.remove("feat/merged", &head).await.unwrap();
        let why = "Its worktree has changes that are not committed";
        assert_eq!(removal, Removal::Refused(why.to_owned()));
        assert!(notes.is_file());
    }
}
