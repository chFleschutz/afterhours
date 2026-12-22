//! One worktree per issue, next to the project's checkout: the branch named after the issue,
//! `git worktree add` from its base, then the project's `setup` command through Git Bash
//! under the step timeout. After the issue's PR merges, the worktree and its local branch go,
//! unless they hold work the merged PR does not.
//!
//! The pipeline depends on the [`Workspace`] trait only. [`GitWorkspace`] is the real one;
//! the pipeline's tests use [`fake::FakeWorkspace`] and never touch a repository.
//! Design doc: "Dashboard" (Worktrees).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::github::Issue;
use crate::runner::{self, CommandEnd, KillSignal};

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
fn slug(title: &str) -> String {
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
    let mut folder = checkout.file_name().unwrap_or_default().to_owned();
    folder.push(".worktrees");
    checkout
        .with_file_name(folder)
        .join(branch.replace('/', "-"))
}

/// How preparing a worktree ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prepared {
    /// Ready for the session at this path.
    Ready(PathBuf),
    /// A kill request ended the setup.
    Killed,
}

/// How removing a merged PR's worktree ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    /// The worktree and its local branch are gone.
    Removed,
    /// There was no worktree for the branch.
    Absent,
    /// The worktree holds work the merged PR does not, so it stays; the text says what.
    Refused(String),
}

/// Makes an issue's worktree ready, and removes it after its PR merged.
pub trait Workspace: Send + Sync + 'static {
    /// Where `branch`'s worktree is, or will be.
    fn path(&self, branch: &str) -> PathBuf;

    /// Creates the worktree for `branch` from `base` (`origin/main` or `origin/<branch>`) and
    /// runs the setup in it. A worktree that is already there is used as it is: a stopped
    /// issue's work stays in it for the resume.
    fn prepare(
        &self,
        issue: u64,
        branch: &str,
        base: &str,
        kill: KillSignal,
    ) -> impl Future<Output = anyhow::Result<Prepared>> + Send;

    /// Removes `branch`'s worktree and deletes the local branch, now that its PR merged with
    /// head commit `merged_head`. Refused when the worktree has uncommitted changes or a
    /// commit the merged head does not contain.
    fn remove(
        &self,
        branch: &str,
        merged_head: &str,
    ) -> impl Future<Output = anyhow::Result<Removal>> + Send;
}

/// The real [`Workspace`]: `git` on `PATH` in the project's checkout, setup through Git Bash.
#[derive(Debug, Clone)]
pub struct GitWorkspace {
    /// The project's main checkout.
    pub checkout: PathBuf,
    /// The setup command, if the project has one.
    pub setup: Option<String>,
    pub git_bash: PathBuf,
    /// The setup's hard timeout.
    pub timeout: Duration,
    /// Where setup logs go: `<logs>/<issue>/setup.log`.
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

    /// Runs the setup and removes the `unfinished` mark once it is through.
    async fn set_up(
        &self,
        setup: &str,
        issue: u64,
        worktree: &Path,
        unfinished: &Path,
        kill: KillSignal,
    ) -> anyhow::Result<Prepared> {
        if let Some(folder) = unfinished.parent() {
            tokio::fs::create_dir_all(folder).await?;
        }
        tokio::fs::write(unfinished, "").await?;
        let prepared = self.run_setup(setup, issue, worktree, kill).await?;
        if matches!(prepared, Prepared::Ready(_)) {
            tokio::fs::remove_file(unfinished).await?;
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
        if !self.git_bash.is_file() {
            bail!(
                "Git Bash is not at {}: set `git_bash` in the config",
                self.git_bash.display()
            );
        }
        let mut command = Command::new(&self.git_bash);
        command.arg("-c").arg(setup).current_dir(worktree);
        let log = self.logs.join(issue.to_string()).join("setup.log");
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
}

/// Runs `git -C <dir> <args>` and returns its trimmed output; a non-zero exit is an error.
async fn git_in(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .await
        .context("cannot run git; is it installed and on PATH?")?;
    if !output.status.success() {
        bail!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

impl Workspace for GitWorkspace {
    fn path(&self, branch: &str) -> PathBuf {
        worktree_path(&self.checkout, branch)
    }

    async fn prepare(
        &self,
        issue: u64,
        branch: &str,
        base: &str,
        kill: KillSignal,
    ) -> anyhow::Result<Prepared> {
        let path = worktree_path(&self.checkout, branch);
        // Marks a worktree whose setup has not finished, so one that failed or was stopped is
        // set up again instead of being taken as ready.
        let unfinished = self.logs.join(issue.to_string()).join("setup.unfinished");
        if path.exists() {
            return match &self.setup {
                Some(setup) if unfinished.exists() => {
                    self.set_up(setup, issue, &path, &unfinished, kill).await
                }
                _ => Ok(Prepared::Ready(path)),
            };
        }
        let changing = self.changing.lock().await;
        self.git(&["fetch", "origin"]).await?;
        // A worktree folder deleted by hand leaves its registration behind, which would
        // refuse the new one.
        self.git(&["worktree", "prune"]).await?;
        let path_text = path
            .to_str()
            .with_context(|| format!("{} is not valid Unicode", path.display()))?;
        if self.has_branch(branch).await {
            self.git(&["worktree", "add", path_text, branch]).await?;
        } else {
            self.git(&[
                "worktree",
                "add",
                "--no-track",
                "-b",
                branch,
                path_text,
                base,
            ])
            .await?;
        }
        drop(changing);
        match &self.setup {
            Some(setup) if !setup.trim().is_empty() => {
                self.set_up(setup, issue, &path, &unfinished, kill).await
            }
            _ => Ok(Prepared::Ready(path)),
        }
    }

    async fn remove(&self, branch: &str, merged_head: &str) -> anyhow::Result<Removal> {
        let path = worktree_path(&self.checkout, branch);
        if !path.exists() {
            return Ok(Removal::Absent);
        }
        if !git_in(&path, &["status", "--porcelain"]).await?.is_empty() {
            return Ok(Removal::Refused(
                "the worktree has uncommitted changes".to_owned(),
            ));
        }
        let _changing = self.changing.lock().await;
        let head = git_in(&path, &["rev-parse", "HEAD"]).await?;
        if head != merged_head {
            // The merged head may be newer (an update-branch on GitHub): fetch it, then the
            // local head must be part of it. GitHub may have deleted the branch on merge,
            // so the head is fetched by its sha when the branches do not bring it.
            self.git(&["fetch", "origin"]).await?;
            if self
                .git(&["cat-file", "-e", &format!("{merged_head}^{{commit}}")])
                .await
                .is_err()
            {
                let _ = self.git(&["fetch", "origin", merged_head]).await;
            }
            let contained = git_in(&path, &["merge-base", "--is-ancestor", &head, merged_head])
                .await
                .is_ok();
            if !contained {
                return Ok(Removal::Refused(
                    "the worktree's branch has commits the merged PR does not".to_owned(),
                ));
            }
        }
        let path_text = path
            .to_str()
            .with_context(|| format!("{} is not valid Unicode", path.display()))?;
        self.git(&["worktree", "remove", path_text]).await?;
        // -D: after a squash or rebase merge the branch is not merged as git sees it, but
        // its every commit is in the merged PR, checked above.
        self.git(&["branch", "-D", branch]).await?;
        Ok(Removal::Removed)
    }
}

/// A [`Workspace`] that only records what it was asked, for the pipeline's tests.
#[cfg(test)]
pub mod fake {
    use std::sync::Mutex;

    use super::*;

    /// Answers with `<root>/<branch with / as ->`, or the error set with [`Self::failing`].
    /// A prepared branch has a worktree until [`Workspace::remove`] removes it, which it
    /// refuses for the branches set with [`Self::dirty`].
    #[derive(Default)]
    pub struct FakeWorkspace {
        pub root: PathBuf,
        error: Option<String>,
        /// `(issue, branch, base)` per call.
        calls: Mutex<Vec<(u64, String, String)>>,
        /// Branches with a worktree.
        present: Mutex<Vec<String>>,
        /// Branches whose worktree has uncommitted work.
        dirty: Mutex<Vec<String>>,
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

        async fn prepare(
            &self,
            issue: u64,
            branch: &str,
            base: &str,
            kill: KillSignal,
        ) -> anyhow::Result<Prepared> {
            self.calls
                .lock()
                .unwrap()
                .push((issue, branch.to_owned(), base.to_owned()));
            if let Some(error) = &self.error {
                bail!("{error}");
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

        async fn remove(&self, branch: &str, merged_head: &str) -> anyhow::Result<Removal> {
            let mut present = self.present.lock().unwrap();
            let Some(index) = present.iter().position(|b| b == branch) else {
                return Ok(Removal::Absent);
            };
            if self.dirty.lock().unwrap().iter().any(|b| b == branch) {
                return Ok(Removal::Refused(
                    "the worktree has uncommitted changes".to_owned(),
                ));
            }
            present.remove(index);
            self.removed
                .lock()
                .unwrap()
                .push((branch.to_owned(), merged_head.to_owned()));
            Ok(Removal::Removed)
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

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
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

    fn workspace(checkout: PathBuf, logs: &Path, setup: Option<&str>) -> GitWorkspace {
        GitWorkspace {
            checkout,
            setup: setup.map(str::to_owned),
            git_bash: PathBuf::from(crate::config::DEFAULT_GIT_BASH),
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
    }

    fn rev_parse(dir: &Path, rev: &str) -> String {
        let output = std::process::Command::new("git")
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

    fn has_local_branch(checkout: &Path, branch: &str) -> bool {
        std::process::Command::new("git")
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
            Removal::Refused("the worktree has uncommitted changes".to_owned())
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

    #[cfg(windows)]
    #[tokio::test]
    async fn the_setup_runs_through_git_bash_in_the_worktree() {
        if !Path::new(crate::config::DEFAULT_GIT_BASH).is_file() {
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
}
