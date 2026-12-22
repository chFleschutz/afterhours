//! The config file (`config.toml`; see `config.example.toml`). Everything specific to the
//! project the pipeline works on lives here, so the pipeline itself stays project-neutral.
//! It sits in one place, `%LOCALAPPDATA%\afterhours\config.toml` ([`default_path`]), so every
//! command works from any folder; `--config` names another. `afterhours init` writes it.
//!
//! Fields are added with the features that read them.

use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::github::MergeMethod;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where the daemon keeps its run log (`afterhours.db`) and session transcripts
    /// (`transcripts/`). Default: `%LOCALAPPDATA%\afterhours`.
    pub data_dir: Option<PathBuf>,
    pub server: ServerConfig,
    pub project: ProjectConfig,
    pub notify: NotifyConfig,
}

/// Phone pushes. Without `ntfy_url` the daemon sends none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    /// The ntfy topic's URL, `https://ntfy.sh/<long-random-topic>`. Anyone who knows it can
    /// read the pushes, so it stays in `config.toml`, which is not committed.
    pub ntfy_url: Option<String>,
    /// What a tapped push opens: the dashboard as the phone reaches it, e.g. the
    /// `tailscale serve` URL. When unset, a push about an issue opens the issue.
    pub dashboard_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// Port of the API and dashboard. The daemon listens on 127.0.0.1 only; the phone reaches
    /// it through `tailscale serve`.
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { port: 7400 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    /// The GitHub repository the driver works on, as `owner/name`.
    pub repo: String,
    /// The GitHub login whose issues the driver picks and whose comments count as the spec.
    /// When unset, the daemon asks `gh api user` at startup.
    pub owner: Option<String>,
    /// How often the driver reads the launched milestone from GitHub, in seconds.
    pub poll_seconds: u64,
    /// The hard timeout of one `claude` session, in minutes.
    pub step_timeout_minutes: u64,
    /// The `claude` executable. When unset, the first `claude.exe` or `claude.cmd` on `PATH`.
    pub claude: Option<PathBuf>,
    /// The prompt that starts an issue's implement session, with [`ISSUE_PLACEHOLDER`] where
    /// the issue's number goes. The driver appends which worktree, branch and base it made.
    pub implement: String,
    /// While this many PRs of a milestone wait for the owner, no new issue of it starts; 0 means
    /// no limit.
    pub max_waiting_prs: u32,
    /// The project's main checkout. Issue worktrees go next to it, in `<path>.worktrees/`.
    pub path: Option<PathBuf>,
    /// The command that makes a new worktree ready to build, run through Git Bash in it
    /// under the step timeout. When unset, a new worktree needs no setup.
    pub setup: Option<String>,
    /// Git Bash, which runs `setup`. When unset, [`DEFAULT_GIT_BASH`].
    pub git_bash: Option<PathBuf>,
    /// Labels whose issues never auto-merge, `auto-merge` or not (aegis-engine:
    /// `needs-gpu`).
    pub no_auto_merge_labels: Vec<String>,
    /// How the driver merges a PR: `merge` (a merge commit), `squash` or `rebase`.
    pub merge_method: MergeMethod,
}

/// What stands for the issue's number in `implement`.
pub const ISSUE_PLACEHOLDER: &str = "{issue}";
/// The implement command when `implement` is not set: the plugin's own skill.
pub const DEFAULT_IMPLEMENT: &str = "/afterhours:implement {issue} auto";
/// How many PRs may wait for the owner when `max_waiting_prs` is not set.
pub const DEFAULT_MAX_WAITING_PRS: u32 = 3;

/// Where Git for Windows installs Git Bash.
pub const DEFAULT_GIT_BASH: &str = "C:/Program Files/Git/bin/bash.exe";

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            repo: String::new(),
            owner: None,
            poll_seconds: 120,
            step_timeout_minutes: 120,
            claude: None,
            implement: DEFAULT_IMPLEMENT.to_owned(),
            max_waiting_prs: DEFAULT_MAX_WAITING_PRS,
            path: None,
            setup: None,
            git_bash: None,
            no_auto_merge_labels: Vec::new(),
            merge_method: MergeMethod::Merge,
        }
    }
}

impl ProjectConfig {
    pub fn step_timeout(&self) -> Duration {
        Duration::from_secs(self.step_timeout_minutes.saturating_mul(60))
    }

    /// Git Bash: `git_bash` when set, else [`DEFAULT_GIT_BASH`].
    pub fn git_bash(&self) -> PathBuf {
        self.git_bash
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_GIT_BASH))
    }
}

impl Config {
    /// Reads the config file. A missing file gives the defaults, so the CLI's client
    /// commands work without one.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text)
                .with_context(|| format!("invalid config file {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text)?;
        if !config.project.implement.contains(ISSUE_PLACEHOLDER) {
            bail!(
                "`[project] implement` must contain {ISSUE_PLACEHOLDER}, where the issue's \
                 number goes"
            );
        }
        Ok(config)
    }

    /// The data directory: `data_dir` when set, else `%LOCALAPPDATA%\afterhours`.
    pub fn data_dir(&self) -> anyhow::Result<PathBuf> {
        resolve_data_dir(self.data_dir.as_deref(), env::var_os("LOCALAPPDATA"))
    }

    /// Base URL of the daemon's API, as the CLI calls it.
    pub fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}", self.server.port)
    }
}

/// The config file's name in the afterhours folder.
pub const CONFIG_FILE: &str = "config.toml";

/// Where the config file is when `--config` is not given:
/// `%LOCALAPPDATA%\afterhours\config.toml`, next to the default data directory.
pub fn default_path() -> anyhow::Result<PathBuf> {
    resolve_default_path(env::var_os("LOCALAPPDATA"))
}

fn resolve_default_path(local_app_data: Option<OsString>) -> anyhow::Result<PathBuf> {
    match local_app_data {
        Some(base) if !base.is_empty() => {
            Ok(PathBuf::from(base).join("afterhours").join(CONFIG_FILE))
        }
        _ => bail!("LOCALAPPDATA is not set: pass the config file with --config"),
    }
}

fn resolve_data_dir(
    configured: Option<&Path>,
    local_app_data: Option<OsString>,
) -> anyhow::Result<PathBuf> {
    if let Some(dir) = configured {
        return Ok(dir.to_owned());
    }
    match local_app_data {
        Some(base) if !base.is_empty() => Ok(PathBuf::from(base).join("afterhours")),
        _ => bail!("LOCALAPPDATA is not set: set data_dir in the config file"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_parses() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        assert_eq!(config.server.port, 7400);
        assert!(!config.project.repo.is_empty());
        assert_eq!(config.project.poll_seconds, 120);
        assert_eq!(
            config.project.step_timeout(),
            Duration::from_secs(2 * 60 * 60)
        );
        assert_eq!(config.project.claude, None);
        assert!(config.project.path.is_some());
        assert_eq!(config.project.git_bash(), Path::new(DEFAULT_GIT_BASH));
        assert_eq!(config.project.no_auto_merge_labels, ["needs-gpu"]);
        assert_eq!(config.project.merge_method, MergeMethod::Merge);
        assert_eq!(config.project.implement, DEFAULT_IMPLEMENT);
        assert_eq!(config.project.max_waiting_prs, DEFAULT_MAX_WAITING_PRS);
        assert_eq!(config.notify, NotifyConfig::default());
    }

    #[test]
    fn the_implement_command_must_say_where_the_issue_goes() {
        let config = Config::parse("[project]\nimplement = '/work-issue {issue} --auto'").unwrap();
        assert_eq!(config.project.implement, "/work-issue {issue} --auto");
        let error = Config::parse("[project]\nimplement = '/work-issue'").unwrap_err();
        assert!(error.to_string().contains("{issue}"), "{error}");
    }

    #[test]
    fn the_review_limit_can_be_set_and_turned_off() {
        for limit in [0, 1] {
            let config = Config::parse(&format!("[project]\nmax_waiting_prs = {limit}")).unwrap();
            assert_eq!(config.project.max_waiting_prs, limit);
        }
        assert!(Config::parse("[project]\nmax_waiting_prs = -1").is_err());
    }

    #[test]
    fn merge_method_defaults_to_merge_and_can_be_set() {
        let config = Config::parse(
            "[project]
",
        )
        .unwrap();
        assert_eq!(config.project.merge_method, MergeMethod::Merge);
        assert!(config.project.no_auto_merge_labels.is_empty());
        for (text, method) in [
            ("merge", MergeMethod::Merge),
            ("squash", MergeMethod::Squash),
            ("rebase", MergeMethod::Rebase),
        ] {
            let config = Config::parse(&format!(
                "[project]
merge_method = '{text}'
"
            ))
            .unwrap();
            assert_eq!(config.project.merge_method, method);
        }
        assert!(
            Config::parse(
                "[project]
merge_method = 'fast-forward'
"
            )
            .is_err()
        );
    }

    #[test]
    fn path_setup_and_git_bash_can_be_set() {
        let config = Config::parse(
            "[project]
path = 'C:/Work Space/aegis-engine'
setup = 'scripts/setup-worktree.sh'
git_bash = 'D:/Git/bin/bash.exe'
",
        )
        .unwrap();
        assert_eq!(
            config.project.path.as_deref(),
            Some(Path::new("C:/Work Space/aegis-engine"))
        );
        assert_eq!(
            config.project.setup.as_deref(),
            Some("scripts/setup-worktree.sh")
        );
        assert_eq!(config.project.git_bash(), Path::new("D:/Git/bin/bash.exe"));
    }

    #[test]
    fn step_timeout_and_claude_can_be_set() {
        let config = Config::parse(
            "[project]
step_timeout_minutes = 30
claude = 'C:/Program Files/nodejs/claude.cmd'
",
        )
        .unwrap();
        assert_eq!(config.project.step_timeout(), Duration::from_secs(30 * 60));
        assert_eq!(
            config.project.claude.as_deref(),
            Some(Path::new("C:/Program Files/nodejs/claude.cmd"))
        );
    }

    #[test]
    fn owner_is_optional_and_poll_seconds_defaults_to_two_minutes() {
        let config = Config::parse(
            "[project]
repo = \"o/r\"
",
        )
        .unwrap();
        assert_eq!(config.project.owner, None);
        assert_eq!(config.project.poll_seconds, 120);

        let config = Config::parse(
            "[project]
owner = \"me\"
poll_seconds = 30
",
        )
        .unwrap();
        assert_eq!(config.project.owner.as_deref(), Some("me"));
        assert_eq!(config.project.poll_seconds, 30);
    }

    #[test]
    fn data_dir_defaults_to_local_app_data() {
        let base = r"C:\Users\me\AppData\Local";
        let dir = resolve_data_dir(None, Some(base.into())).unwrap();
        assert_eq!(dir, Path::new(base).join("afterhours"));
        assert!(resolve_data_dir(None, None).is_err());
    }

    #[test]
    fn the_config_file_defaults_to_the_afterhours_folder() {
        let base = r"C:\Users\me\AppData\Local";
        let path = resolve_default_path(Some(base.into())).unwrap();
        assert_eq!(path, Path::new(base).join("afterhours").join("config.toml"));
        assert!(resolve_default_path(None).is_err());
        assert!(resolve_default_path(Some("".into())).is_err());
    }

    #[test]
    fn a_configured_data_dir_wins() {
        let config = Config::parse("data_dir = 'D:/after hours'\n").unwrap();
        assert_eq!(config.data_dir().unwrap(), Path::new("D:/after hours"));
    }

    #[test]
    fn notify_is_off_by_default_and_can_be_set() {
        assert_eq!(Config::parse("").unwrap().notify, NotifyConfig::default());
        let config = Config::parse(
            "[notify]
ntfy_url = 'https://ntfy.sh/topic'
dashboard_url = 'https://pc.tailnet.ts.net/'
",
        )
        .unwrap();
        assert_eq!(
            config.notify.ntfy_url.as_deref(),
            Some("https://ntfy.sh/topic")
        );
        assert_eq!(
            config.notify.dashboard_url.as_deref(),
            Some("https://pc.tailnet.ts.net/")
        );
    }

    #[test]
    fn an_empty_file_gives_the_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(Config::parse("[server]\nprot = 1\n").is_err());
    }

    #[test]
    fn a_missing_file_gives_the_defaults() {
        let config = Config::load(Path::new("does-not-exist.toml")).unwrap();
        assert_eq!(config.api_base(), "http://127.0.0.1:7400");
    }
}
