//! One worktree per issue, next to the project's checkout: the branch named after the issue,
//! `git worktree add` from its base, then the project's `setup` command through Git Bash
//! under the step timeout.
//!
//! The pipeline depends on the [`Workspace`] trait only. [`GitWorkspace`] is the real one;
//! the pipeline's tests use [`fake::FakeWorkspace`] and never touch a repository.
//! Design doc: "Dashboard" (Worktrees).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::process::Command;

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

/// Makes an issue's worktree ready.
pub trait Workspace: Send + Sync + 'static {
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
}

impl GitWorkspace {
    async fn git(&self, args: &[&str]) -> anyhow::Result<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.checkout)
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

    async fn has_branch(&self, branch: &str) -> bool {
        let reference = format!("refs/heads/{branch}");
        self.git(&["rev-parse", "--verify", "--quiet", &reference])
            .await
            .is_ok()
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

impl Workspace for GitWorkspace {
    async fn prepare(
        &self,
        issue: u64,
        branch: &str,
        base: &str,
        kill: KillSignal,
    ) -> anyhow::Result<Prepared> {
        let path = worktree_path(&self.checkout, branch);
        if path.exists() {
            return Ok(Prepared::Ready(path));
        }
        self.git(&["fetch", "origin"]).await?;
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
        match &self.setup {
            Some(setup) if !setup.trim().is_empty() => {
                self.run_setup(setup, issue, &path, kill).await
            }
            _ => Ok(Prepared::Ready(path)),
        }
    }
}

/// A [`Workspace`] that only records what it was asked, for the pipeline's tests.
#[cfg(test)]
pub mod fake {
    use std::sync::Mutex;

    use super::*;

    /// Answers with `<root>/<branch with / as ->`, or the error set with [`Self::failing`].
    #[derive(Default)]
    pub struct FakeWorkspace {
        pub root: PathBuf,
        error: Option<String>,
        /// `(issue, branch, base)` per call.
        calls: Mutex<Vec<(u64, String, String)>>,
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
    }

    impl Workspace for FakeWorkspace {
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
            Ok(Prepared::Ready(self.root.join(branch.replace('/', "-"))))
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

        let failing = workspace(checkout, root.path(), Some("echo broken >&2; exit 3"));
        let error = failing
            .prepare(6, "feat/broken", "origin/main", KillSignal::never())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("exit code 3") && error.contains("broken"),
            "{error}"
        );
    }
}
