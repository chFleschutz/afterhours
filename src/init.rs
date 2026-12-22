//! `afterhours init`: points afterhours at a project from inside its checkout. It reads the
//! GitHub repository from the `origin` remote, writes the config file, creates the labels the
//! pipeline reads and checks what sessions need (`gh` signed in, `claude`, Git Bash, the
//! project's `CLAUDE.md` / `AGENTS.md`).
//!
//! [`github_repo`], [`render_config`] and [`render_checks`] are the pure parts; [`run`] does
//! the git, file and GitHub work.
//!
//! Design doc: "Stack and structure" (One process, CLI).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};

use crate::config::{Config, DEFAULT_GIT_BASH};
use crate::github::GraphqlGithub;
use crate::picker;
use crate::runner::ClaudeRunner;
use crate::setup;

/// Worktree setup scripts `init` looks for, relative to the checkout; the first that exists
/// becomes `setup`.
pub const SETUP_CANDIDATES: &[&str] = &["scripts/setup-worktree.sh"];

/// The files a project's sessions read for how to build and test it.
pub const INSTRUCTION_FILES: &[&str] = &["CLAUDE.md", "AGENTS.md"];

/// What `init` writes into the config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitPlan {
    /// `owner/name`.
    pub repo: String,
    /// The `gh` login, when it is signed in.
    pub owner: Option<String>,
    /// The checkout, with forward slashes.
    pub path: String,
    /// The worktree setup command, when the checkout has one of [`SETUP_CANDIDATES`].
    pub setup: Option<String>,
}

/// `owner/name` of a GitHub remote URL: `https://github.com/o/r(.git)`,
/// `git@github.com:o/r(.git)` or `ssh://git@github.com/o/r(.git)`. `None` for other hosts.
pub fn github_repo(remote_url: &str) -> Option<String> {
    let url = remote_url.trim();
    let rest = [
        "https://github.com/",
        "http://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
        "git://github.com/",
    ]
    .iter()
    .find_map(|prefix| strip_prefix_ignore_case(url, prefix))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, name) = rest.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (valid(owner) && valid(name)).then(|| format!("{owner}/{name}"))
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// The config file `init` writes: the plan's fields, with the settings people change most
/// next to them as comments.
pub fn render_config(plan: &InitPlan) -> String {
    let mut text = String::new();
    let _ = writeln!(
        text,
        "# Written by `afterhours init`. Every setting is described in config.example.toml\n\
         # in the afterhours repository.\n\
         \n\
         [project]\n\
         # GitHub repository the driver works on.\n\
         repo = {}\n\
         \n\
         # Your GitHub login: only issues you wrote are picked, and a comment from anyone else\n\
         # is flagged.\n\
         {}\n\
         \n\
         # The project's main checkout. Each issue gets a worktree next to it, in\n\
         # <path>.worktrees/.\n\
         path = {}\n\
         \n\
         # The command that makes a new worktree ready to build, run through Git Bash inside it.",
        toml_string(&plan.repo),
        plan.owner.as_ref().map_or_else(
            || "# owner = \"your-github-login\"".to_owned(),
            |owner| format!("owner = {}", toml_string(owner))
        ),
        toml_string(&plan.path),
    );
    match &plan.setup {
        Some(setup) => {
            let _ = writeln!(text, "setup = {}", toml_string(setup));
        }
        None => text.push_str("# setup = \"scripts/setup-worktree.sh\"\n"),
    }
    text.push_str(
        "\n\
         # Labels whose issues never auto-merge, even with the `auto-merge` label.\n\
         no_auto_merge_labels = []\n\
         \n\
         # How a PR the merge gate lets through is merged: \"merge\", \"squash\" or \"rebase\".\n\
         # merge_method = \"merge\"\n\
         \n\
         # With this many PRs waiting for you, no new issue starts. 0 means no limit.\n\
         max_waiting_prs = 3\n\
         \n\
         # The prompt that starts an issue's implement session, if the project has its own\n\
         # command (config.example.toml says what it must do).\n\
         # implement = \"/afterhours:implement {issue} auto\"\n\
         \n\
         [notify]\n\
         # Phone pushes through ntfy, when something needs you. The topic URL works like a\n\
         # password, so pick a long random topic.\n\
         # ntfy_url = \"https://ntfy.sh/<long-random-topic>\"\n",
    );
    text
}

/// A TOML basic string.
fn toml_string(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for c in value.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(quoted, "\\u{:04X}", c as u32);
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// One line of `init`'s report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub ok: bool,
    /// What was checked or done.
    pub what: String,
    /// What to do about it when it is not ok.
    pub fix: Option<String>,
}

impl Check {
    fn ok(what: impl Into<String>) -> Self {
        Self {
            ok: true,
            what: what.into(),
            fix: None,
        }
    }

    fn fail(what: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            ok: false,
            what: what.into(),
            fix: Some(fix.into()),
        }
    }
}

/// The report: one `ok` or `!!` line per check, its fix indented under it.
pub fn render_checks(checks: &[Check]) -> String {
    let mut text = String::new();
    for check in checks {
        let mark = if check.ok { "ok" } else { "!!" };
        let _ = writeln!(text, "  {mark}  {}", check.what);
        if let Some(fix) = &check.fix {
            let _ = writeln!(text, "      {fix}");
        }
    }
    text
}

/// Points afterhours at the git checkout that contains `dir`: writes `config_path` (refused
/// when it exists, unless `force`), creates the pipeline's labels and prints the checks and
/// the next steps.
pub async fn run(dir: &Path, config_path: &Path, force: bool) -> anyhow::Result<()> {
    if config_path.exists() && !force {
        bail!(
            "{} exists already. afterhours works on one project at a time: \
             pass --force to point it at this one instead.",
            config_path.display()
        );
    }
    let root = checkout_root(dir)?;
    let remote = git(&root, &["remote", "get-url", "origin"])
        .context("cannot read the `origin` remote: init needs a GitHub clone")?;
    let Some(repo) = github_repo(&remote) else {
        bail!("`origin` is {remote}, not a GitHub repository");
    };
    let setup = SETUP_CANDIDATES
        .iter()
        .find(|candidate| root.join(candidate).is_file())
        .map(|candidate| (*candidate).to_owned());
    let plan = InitPlan {
        repo: repo.clone(),
        owner: crate::github::gh_login().await.ok(),
        path: root.to_string_lossy().replace('\\', "/"),
        setup,
    };
    let text = render_config(&plan);
    let config = Config::parse(&text).context("init wrote a config it cannot read back")?;
    if let Some(folder) = config_path.parent() {
        std::fs::create_dir_all(folder)
            .with_context(|| format!("cannot create {}", folder.display()))?;
    }
    std::fs::write(config_path, &text)
        .with_context(|| format!("cannot write {}", config_path.display()))?;

    println!("afterhours now works on {repo} ({})", plan.path);
    println!("Config: {}", config_path.display());
    println!();
    print!("{}", render_checks(&checks(&root, &plan).await));
    println!();
    let named = crate::config::default_path().is_ok_and(|default| default == config_path);
    let named = (!named).then_some(config_path);
    print!("{}", render_next(named, &config.api_base()));
    Ok(())
}

/// The commands that come after `init`. Each names the config file when it is not the
/// default one (`config`), which it would not find otherwise.
pub fn render_next(config: Option<&Path>, dashboard: &str) -> String {
    let option = config.map_or_else(String::new, |path| {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        format!(" --config \"{}\"", path.display())
    });
    let mut text = "Next:\n".to_owned();
    for (command, does) in [
        (
            "serve",
            format!("run the daemon; its dashboard is at {dashboard}"),
        ),
        (
            "start \"<milestone>\"",
            "work through a milestone's issues, or start it from the dashboard".to_owned(),
        ),
        (
            "install",
            "start the daemon at every logon instead of by hand".to_owned(),
        ),
    ] {
        let _ = writeln!(text, "  afterhours{option} {command}\n      {does}");
    }
    text
}

async fn checks(root: &Path, plan: &InitPlan) -> Vec<Check> {
    let mut checks = Vec::new();
    let signed_in = Command::new("gh")
        .args(["auth", "status"])
        .output()
        .is_ok_and(|output| output.status.success());
    if signed_in {
        checks.push(labels_check(&plan.repo).await);
    } else {
        checks.push(Check::fail(
            "GitHub CLI is not signed in, so no labels were created",
            "run `gh auth login`, then `afterhours labels`",
        ));
    }
    checks.push(match ClaudeRunner::new(None) {
        Ok(_) => Check::ok("Claude Code found on PATH"),
        Err(_) => Check::fail(
            "Claude Code (claude) is not on PATH",
            "install Claude Code, or set `claude` in the config",
        ),
    });
    checks.push(if Path::new(DEFAULT_GIT_BASH).is_file() {
        Check::ok(format!("Git Bash at {DEFAULT_GIT_BASH}"))
    } else {
        Check::fail(
            format!("no Git Bash at {DEFAULT_GIT_BASH}"),
            "install Git for Windows, or set `git_bash` in the config",
        )
    });
    let main = format!("origin/{}", picker::MAIN);
    checks.push(
        match git(root, &["rev-parse", "--verify", "--quiet", &main]) {
            Ok(_) => Check::ok(format!("worktrees branch from {main}")),
            Err(_) => Check::fail(
                format!("no {main} in this checkout"),
                "afterhours branches from `main` and merges into it: run `git fetch origin`, or \
             rename the default branch on GitHub",
            ),
        },
    );
    checks.push(match &plan.setup {
        Some(setup) => Check::ok(format!("worktree setup: {setup}")),
        None => Check::ok("no worktree setup script found; set `setup` if new worktrees need one"),
    });
    let instructions = INSTRUCTION_FILES
        .iter()
        .find(|name| root.join(name).is_file());
    checks.push(match instructions {
        Some(name) => Check::ok(format!("{name} found: sessions read it to build and test")),
        None => Check::fail(
            "no CLAUDE.md or AGENTS.md in the project",
            "add one saying how to build, test and check the project; sessions rely on it",
        ),
    });
    checks
}

async fn labels_check(repo: &str) -> Check {
    let created = async {
        let github = GraphqlGithub::connect(repo).await?;
        setup::create_labels(&github).await
    };
    match created.await {
        Ok(created) if created.is_empty() => Check::ok("labels: all there already"),
        Ok(created) => Check::ok(format!("labels created: {}", created.join(", "))),
        Err(error) => Check::fail(
            format!("cannot create the labels: {error:#}"),
            "fix that, then run `afterhours labels`",
        ),
    }
}

/// The top folder of the git checkout that contains `dir`.
fn checkout_root(dir: &Path) -> anyhow::Result<PathBuf> {
    let root = git(dir, &["rev-parse", "--show-toplevel"])
        .with_context(|| format!("{} is not inside a git checkout", dir.display()))?;
    Ok(PathBuf::from(root))
}

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("cannot run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_remotes_give_owner_and_name() {
        for url in [
            "https://github.com/chFleschutz/aegis-engine.git",
            "https://github.com/chFleschutz/aegis-engine",
            "https://github.com/chFleschutz/aegis-engine/",
            "git@github.com:chFleschutz/aegis-engine.git",
            "ssh://git@github.com/chFleschutz/aegis-engine.git",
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
            "git@bitbucket.org:o/r.git",
            "https://github.com/o",
            "https://github.com/o/r/tree/main",
            "C:/repos/r",
            "",
        ] {
            assert_eq!(github_repo(url), None, "{url}");
        }
    }

    #[test]
    fn the_written_config_reads_back() {
        let plan = InitPlan {
            repo: "o/r".to_owned(),
            owner: Some("me".to_owned()),
            path: "C:/Work Space/it's \"quoted\" \\ here".to_owned(),
            setup: Some("scripts/setup-worktree.sh".to_owned()),
        };
        let config = Config::parse(&render_config(&plan)).unwrap();
        assert_eq!(config.project.repo, "o/r");
        assert_eq!(config.project.owner.as_deref(), Some("me"));
        assert_eq!(config.project.max_waiting_prs, 3);
        assert_eq!(config.project.implement, crate::config::DEFAULT_IMPLEMENT);
        assert_eq!(
            config.project.path.as_deref(),
            Some(Path::new("C:/Work Space/it's \"quoted\" \\ here"))
        );
        assert_eq!(
            config.project.setup.as_deref(),
            Some("scripts/setup-worktree.sh")
        );
        assert!(config.project.no_auto_merge_labels.is_empty());
        assert_eq!(config.notify.ntfy_url, None);
    }

    #[test]
    fn without_a_setup_script_setup_stays_a_comment() {
        let plan = InitPlan {
            repo: "o/r".to_owned(),
            owner: None,
            path: "C:/r".to_owned(),
            setup: None,
        };
        let text = render_config(&plan);
        assert!(text.contains("# setup = "), "{text}");
        let project = Config::parse(&text).unwrap().project;
        assert_eq!(project.setup, None);
        assert_eq!(project.owner, None);
    }

    #[test]
    fn the_next_steps_name_a_config_that_is_not_the_default() {
        let default = render_next(None, "http://127.0.0.1:7400");
        assert!(default.contains("  afterhours serve\n"), "{default}");
        assert!(default.contains("http://127.0.0.1:7400"), "{default}");

        let path = std::path::absolute("other dir/config.toml").unwrap();
        let other = render_next(Some(&path), "http://127.0.0.1:7401");
        for command in ["serve", "start \"<milestone>\"", "install"] {
            let line = format!("  afterhours --config \"{}\" {command}\n", path.display());
            assert!(other.contains(&line), "{other}");
        }
        assert!(other.contains("http://127.0.0.1:7401"), "{other}");
    }

    #[test]
    fn failed_checks_show_their_fix() {
        let text = render_checks(&[
            Check::ok("Claude Code found on PATH"),
            Check::fail("no CLAUDE.md or AGENTS.md", "add one"),
        ]);
        assert_eq!(
            text,
            "  ok  Claude Code found on PATH\n  !!  no CLAUDE.md or AGENTS.md\n      add one\n"
        );
    }

    #[tokio::test]
    async fn an_existing_config_is_kept_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[project]\nrepo = 'o/kept'\n").unwrap();
        let error = run(dir.path(), &config, false).await.unwrap_err();
        assert!(error.to_string().contains("--force"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "[project]\nrepo = 'o/kept'\n"
        );
    }
}
