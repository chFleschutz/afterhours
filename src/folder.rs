//! From any folder to the project it belongs to: the main checkout and its GitHub repository.
//! The owner opens whatever folder they stand in, so a subfolder, a linked worktree (of
//! afterhours, or one under `.claude/worktrees`) and the main checkout all give the same project.
//!
//! [`github_repo`] is the pure part; [`resolve`] asks `git` and never writes anything.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model::{Fix, Problem, ProblemKind};
use crate::quiet;

/// How long `git` may take. A drive on the network may be gone.
const PATIENCE: Duration = Duration::from_secs(20);

/// What a folder leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// The main checkout, or the folder itself when it is in none.
    pub path: PathBuf,
    /// `owner/name` as `origin` spells it, or why the folder is no project afterhours can
    /// work on.
    pub repo: Result<String, Problem>,
}

impl Folder {
    /// The project's id: the repository, or the path without one. In lower case, because
    /// neither GitHub nor Windows tells two spellings apart.
    pub fn id(&self) -> String {
        match &self.repo {
            Ok(repo) => repo.to_lowercase(),
            Err(_) => self.path.to_string_lossy().to_lowercase(),
        }
    }
}

/// Finds the project of a folder. A relative one starts at the working directory.
pub async fn resolve(folder: &Path) -> Folder {
    let folder = normal(folder);
    let path = match main_checkout(&folder).await {
        Ok(path) => path,
        Err(problem) => {
            return Folder {
                path: folder,
                repo: Err(problem),
            };
        }
    };
    let repo = origin(&path).await;
    Folder { path, repo }
}

/// `owner/name` of a GitHub remote URL, in every form `git` takes: `https://` with or without a
/// user before the host, `ssh://`, `git@github.com:o/r` and GitHub's ssh over port 443
/// (`ssh.github.com`), each with or without `.git`. `None` for other hosts.
pub fn github_repo(remote_url: &str) -> Option<String> {
    let (host, path) = host_and_path(remote_url)?;
    let ours = ["github.com", "www.github.com", "ssh.github.com"];
    if !ours.iter().any(|name| name.eq_ignore_ascii_case(host)) {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    let valid = |part: &str| {
        let ordinary = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        !part.is_empty() && part != "." && part != ".." && part.chars().all(ordinary)
    };
    (valid(owner) && valid(name)).then(|| format!("{owner}/{name}"))
}

/// The host of a remote URL, without user, password and port, and what comes after it. `None`
/// for a folder on this PC.
fn host_and_path(url: &str) -> Option<(&str, &str)> {
    let url = url.trim();
    let (host, path) = match url.split_once("://") {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("file") => return None,
        Some((_, rest)) => rest.split_once('/')?,
        // `git@github.com:o/r`. A single letter there is a drive.
        None => url.split_once(':').filter(|(host, _)| host.len() > 1)?,
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = host.split_once(':').map_or(host, |(host, _)| host);
    Some((host, path))
}

pub fn gone(folder: &Path) -> Problem {
    Problem {
        kind: ProblemKind::FolderGone,
        text: format!("The folder {} is gone.", folder.display()),
        fix: Some(Fix::ChooseFolder),
    }
}

/// The folder is there, but it holds another repository than the project's.
pub fn of_another(folder: &Path, found: &str, repo: &str) -> Problem {
    Problem {
        kind: ProblemKind::FolderGone,
        text: format!("{} belongs to {found}, not to {repo}.", folder.display()),
        fix: Some(Fix::ChooseFolder),
    }
}

/// The first entry of `git worktree list` is the main checkout, wherever git is asked.
async fn main_checkout(folder: &Path) -> Result<PathBuf, Problem> {
    let there = tokio::fs::metadata(folder).await;
    if !there.is_ok_and(|there| there.is_dir()) {
        return Err(gone(folder));
    }
    let list = git(folder, &["worktree", "list", "--porcelain"])
        .await
        .map_err(|error| error.problem(folder))?;
    let mut lines = list.lines();
    let first = lines.next().unwrap_or_default();
    let path = native(first.strip_prefix("worktree ").unwrap_or(first));
    if lines.next() == Some("bare") {
        return Err(not_a_repository(format!(
            "{} is a bare repository, and work needs a checkout.",
            path.display()
        )));
    }
    if path.join(".git").exists() {
        return Ok(path);
    }
    // A submodule's git folder lies in the outer repository, and the list names that one.
    match git(&path, &["rev-parse", "--show-toplevel"]).await {
        Ok(checkout) => Ok(native(&checkout)),
        Err(error) => Err(error.problem(folder)),
    }
}

async fn origin(checkout: &Path) -> Result<String, Problem> {
    let place = checkout.display();
    let text = match git(checkout, &["remote", "get-url", "origin"]).await {
        Ok(url) => match github_repo(&url) {
            Some(repo) => return Ok(repo),
            // Only the host: the rest of the URL can hold a password.
            None => match host_and_path(&url) {
                Some((host, _)) => format!("The origin of {place} is {host}, not GitHub"),
                None => format!("The origin of {place} is a folder, not GitHub"),
            },
        },
        Err(Git::Missing) => return Err(Git::Missing.problem(checkout)),
        Err(Git::Refused(_)) => format!("{place} has no remote \"origin\" on GitHub"),
    };
    Err(Problem {
        kind: ProblemKind::NoRemote,
        text,
        fix: Some(Fix::Retry),
    })
}

fn not_a_repository(text: String) -> Problem {
    Problem {
        kind: ProblemKind::NotARepository,
        text,
        fix: Some(Fix::ChooseFolder),
    }
}

/// Why `git` gave no answer.
enum Git {
    Missing,
    /// What it wrote instead.
    Refused(String),
}

impl Git {
    fn problem(self, folder: &Path) -> Problem {
        let folder = folder.display();
        match self {
            Self::Missing => Problem {
                kind: ProblemKind::NoGit,
                text: "Git is missing: install it from git-scm.com, then start afterhours again."
                    .to_owned(),
                fix: None,
            },
            Self::Refused(said) if said.contains("not a git repository (or any") => {
                not_a_repository(format!("{folder} is not in a git repository."))
            }
            // For example a folder of another user, or a worktree whose main checkout is gone.
            Self::Refused(said) => {
                let line = said.lines().next().unwrap_or_default();
                let line = line.strip_prefix("fatal: ").unwrap_or(line);
                not_a_repository(format!("Git cannot read {folder}: {line}."))
            }
        }
    }
}

async fn git(folder: &Path, args: &[&str]) -> Result<String, Git> {
    git_within(PATIENCE, folder, args).await
}

async fn git_within(patience: Duration, folder: &Path, args: &[&str]) -> Result<String, Git> {
    let mut command = quiet::command("git");
    command
        .arg("-C")
        .arg(folder)
        .args(args)
        // [`Git::problem`] reads what it says.
        .env("LC_ALL", "C")
        .kill_on_drop(true);
    let output = tokio::time::timeout(patience, command.output())
        .await
        .map_err(|_| Git::Refused(format!("no answer within {} s", patience.as_secs())))?
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Git::Missing,
            _ => Git::Refused(error.to_string()),
        })?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(Git::Refused(said.trim().to_owned()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The folder as an absolute path in one spelling: no `.`, no `..`, no separator at the end.
fn normal(folder: &Path) -> PathBuf {
    let folder = std::path::absolute(folder).unwrap_or_else(|_| folder.to_owned());
    folder.components().collect()
}

/// A path as `git` prints it, with this system's separators.
fn native(path: &str) -> PathBuf {
    path.replace('/', std::path::MAIN_SEPARATOR_STR).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `git` in a test's own repository, without the owner's settings.
    async fn run(dir: &Path, args: &[&str]) {
        let output = quiet::command("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "protocol.file.allow=always",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=none"])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .await
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?}: {said}");
    }

    /// A repository with one commit at `dir`, and `origin` when it is given.
    async fn repository(dir: &Path, origin: Option<&str>) {
        std::fs::create_dir_all(dir).unwrap();
        run(dir, &["init", "--quiet"]).await;
        run(dir, &["commit", "--quiet", "--allow-empty", "-m", "first"]).await;
        if let Some(url) = origin {
            run(dir, &["remote", "add", "origin", url]).await;
        }
    }

    /// The temporary folder can have a short name (`RUNNER~1`) that `git` writes out.
    fn same(one: &Path, other: &Path) -> bool {
        std::fs::canonicalize(one).unwrap() == std::fs::canonicalize(other).unwrap()
    }

    fn kind(folder: &Folder) -> ProblemKind {
        folder.repo.as_ref().unwrap_err().kind
    }

    const ORIGIN: &str = "https://github.com/Me/Engine.git";

    #[tokio::test]
    async fn every_folder_of_a_checkout_gives_its_main_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("engine");
        repository(&main, Some(ORIGIN)).await;
        let inside = main.join("src").join("deep");
        std::fs::create_dir_all(&inside).unwrap();
        let linked = dir.path().join("engine.worktrees").join("feat-1");
        let claude = main.join(".claude").join("worktrees").join("a-1");
        for path in [&linked, &claude] {
            let path = path.to_str().unwrap();
            run(&main, &["worktree", "add", "--quiet", "--detach", path]).await;
        }
        let inside_linked = linked.join("src");
        std::fs::create_dir_all(&inside_linked).unwrap();

        for from in [&main, &inside, &linked, &inside_linked, &claude] {
            let folder = resolve(from).await;
            assert_eq!(folder.repo.as_deref(), Ok("Me/Engine"), "{from:?}");
            assert!(same(&folder.path, &main), "{from:?} gives {folder:?}");
            assert_eq!(folder.id(), "me/engine");
        }
    }

    #[tokio::test]
    async fn spaces_and_umlauts_in_a_path_survive() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("Bücher & Käse (1)");
        repository(&main, Some("git@github.com:me/engine.git")).await;
        let inside = main.join("Größe 2");
        std::fs::create_dir_all(&inside).unwrap();
        let folder = resolve(&inside).await;
        assert_eq!(folder.repo.as_deref(), Ok("me/engine"));
        assert!(folder.path.ends_with("Bücher & Käse (1)"), "{folder:?}");
        assert!(!folder.path.to_string_lossy().contains('/'), "{folder:?}");
        assert!(same(&folder.path, &main));
    }

    #[tokio::test]
    async fn a_submodule_gives_its_own_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let (outer, inner) = (dir.path().join("outer"), dir.path().join("inner"));
        repository(&outer, None).await;
        repository(&inner, None).await;
        let add = ["submodule", "--quiet", "add", "../inner", "libs/inner"];
        run(&outer, &add).await;
        let checkout = outer.join("libs").join("inner");
        let url = "https://github.com/me/inner";
        run(&checkout, &["remote", "set-url", "origin", url]).await;
        let folder = resolve(&checkout).await;
        assert_eq!(folder.repo.as_deref(), Ok("me/inner"));
        assert!(same(&folder.path, &checkout), "{folder:?}");
    }

    #[tokio::test]
    async fn a_folder_that_is_gone_keeps_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("a").join("..").join("moved away");
        let folder = resolve(&gone).await;
        assert_eq!(kind(&folder), ProblemKind::FolderGone);
        assert_eq!(folder.path, dir.path().join("moved away"));
        let problem = folder.repo.unwrap_err();
        assert_eq!(problem.fix, Some(Fix::ChooseFolder));
        assert!(problem.text.contains("moved away"), "{problem:?}");
    }

    #[tokio::test]
    async fn a_folder_outside_git_is_no_repository() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("Plain");
        std::fs::create_dir(&plain).unwrap();
        let folder = resolve(&plain).await;
        assert_eq!(kind(&folder), ProblemKind::NotARepository);
        assert_eq!(folder.path, plain);
        assert_eq!(folder.id(), plain.to_str().unwrap().to_lowercase());
        let text = folder.repo.unwrap_err().text;
        assert!(text.ends_with("is not in a git repository."), "{text}");
    }

    #[tokio::test]
    async fn a_bare_repository_is_refused_also_from_its_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        repository(&source, None).await;
        run(
            dir.path(),
            &["clone", "--quiet", "--bare", "source", "bare"],
        )
        .await;
        let bare = dir.path().join("bare");
        let linked = dir.path().join("linked");
        let path = linked.to_str().unwrap();
        run(&bare, &["worktree", "add", "--quiet", "--detach", path]).await;
        for from in [&bare, &linked] {
            let folder = resolve(from).await;
            assert_eq!(kind(&folder), ProblemKind::NotARepository, "{from:?}");
            let text = folder.repo.unwrap_err().text;
            assert!(text.contains("bare"), "{text}");
        }
    }

    #[tokio::test]
    async fn an_origin_that_is_not_on_github_is_named_without_its_password() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("engine");
        repository(&main, None).await;
        let folder = resolve(&main).await;
        assert_eq!(kind(&folder), ProblemKind::NoRemote);
        assert!(same(&folder.path, &main));
        let url = "https://me:secret@gitlab.com/me/engine.git";
        run(&main, &["remote", "add", "origin", url]).await;
        let problem = resolve(&main).await.repo.unwrap_err();
        assert_eq!(problem.kind, ProblemKind::NoRemote);
        assert!(problem.text.contains("gitlab.com"), "{problem:?}");
        assert!(!problem.text.contains("secret"), "{problem:?}");
        run(&main, &["remote", "set-url", "origin", "C:/repos/engine"]).await;
        let problem = resolve(&main).await.repo.unwrap_err();
        assert!(problem.text.contains("is a folder"), "{problem:?}");
    }

    #[tokio::test]
    async fn a_git_that_does_not_answer_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let args = ["-c", "alias.wait=!sleep 2", "wait"];
        let answer = git_within(Duration::from_millis(300), dir.path(), &args).await;
        let Err(Git::Refused(said)) = answer else {
            panic!("it answered");
        };
        assert!(said.contains("no answer"), "{said}");
    }

    #[test]
    fn what_git_says_about_a_folder_it_does_not_trust_is_shown() {
        let said = "fatal: detected dubious ownership in repository at 'D:/x'\nTo add ...";
        let problem = Git::Refused(said.to_owned()).problem(Path::new("D:/x"));
        assert_eq!(problem.kind, ProblemKind::NotARepository);
        let text = "Git cannot read D:/x: detected dubious ownership in repository at 'D:/x'.";
        assert_eq!(problem.text, text);
        let said = "fatal: not a git repository: D:/old/.git/worktrees/x";
        let problem = Git::Refused(said.to_owned()).problem(Path::new("D:/x"));
        assert!(problem.text.contains("D:/old"), "{problem:?}");
        let problem = Git::Missing.problem(Path::new("D:/x"));
        assert_eq!((problem.kind, problem.fix), (ProblemKind::NoGit, None));
    }

    #[test]
    fn github_remotes_give_owner_and_name() {
        for url in [
            "https://github.com/chFleschutz/aegis-engine.git",
            "https://github.com/chFleschutz/aegis-engine",
            "https://github.com/chFleschutz/aegis-engine/",
            "https://chFleschutz@github.com/chFleschutz/aegis-engine.git",
            "https://user:token@github.com/chFleschutz/aegis-engine",
            "https://www.github.com/chFleschutz/aegis-engine",
            "git@github.com:chFleschutz/aegis-engine.git",
            "github.com:chFleschutz/aegis-engine.git",
            "ssh://git@github.com/chFleschutz/aegis-engine.git",
            "ssh://git@github.com:22/chFleschutz/aegis-engine.git",
            "ssh://git@ssh.github.com:443/chFleschutz/aegis-engine.git",
            "git@ssh.github.com:chFleschutz/aegis-engine.git",
            "git://github.com/chFleschutz/aegis-engine.git",
            "  HTTPS://GitHub.com/chFleschutz/aegis-engine.git\n",
        ] {
            assert_eq!(
                github_repo(url).as_deref(),
                Some("chFleschutz/aegis-engine"),
                "{url}"
            );
        }
        assert_eq!(
            github_repo("https://github.com/o/my.repo_1.git").as_deref(),
            Some("o/my.repo_1")
        );
    }

    #[test]
    fn other_remotes_give_none() {
        for url in [
            "https://gitlab.com/o/r.git",
            "https://github.com.example.com/o/r.git",
            "https://example.com/github.com/o/r.git",
            "https://github.com@example.com/o/r.git",
            "git@bitbucket.org:o/r.git",
            "https://github.com/o",
            "https://github.com/o/..",
            "https://github.com/o/r/tree/main",
            "https://github.com/o/r with space",
            "file:///C:/repos/r",
            "C:/repos/r",
            "C:\\repos\\r",
            "../r",
            "",
        ] {
            assert_eq!(github_repo(url), None, "{url}");
        }
    }
}
