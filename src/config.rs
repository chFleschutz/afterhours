//! The config file (`config.toml`; see `config.example.toml`). Everything specific to the
//! project the pipeline works on lives here, so the pipeline itself stays project-neutral.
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where the daemon keeps its run log (`afterhours.db`) and session transcripts
    /// (`transcripts/`). Default: `%LOCALAPPDATA%\afterhours`.
    pub data_dir: Option<PathBuf>,
    pub server: ServerConfig,
    pub project: ProjectConfig,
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
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            repo: String::new(),
            owner: None,
            poll_seconds: 120,
            step_timeout_minutes: 120,
            claude: None,
        }
    }
}

impl ProjectConfig {
    pub fn step_timeout(&self) -> Duration {
        Duration::from_secs(self.step_timeout_minutes.saturating_mul(60))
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
        Ok(toml::from_str(text)?)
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
    fn a_configured_data_dir_wins() {
        let config = Config::parse("data_dir = 'D:/after hours'\n").unwrap();
        assert_eq!(config.data_dir().unwrap(), Path::new("D:/after hours"));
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
