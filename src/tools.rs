//! What the app asks of this PC: whether `gh` and `claude` are there and signed in, as a
//! [`Problem`] with the button that fixes it, the terminal window in which the owner signs in,
//! where a folder leads, and Git Bash, Explorer and VS Code. A check costs no tokens and at most
//! one small request to GitHub.
//!
//! What the programs print is read by the pure [`login`] and [`claude_sign_in`]. The app depends
//! on the [`Tools`] trait; [`PcTools`] is the real one and tests use [`fake::FakeTools`].

use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::clock::now_unix;
use crate::folder::{self, Folder};
use crate::model::{Fix, Problem, ProblemKind};
use crate::{home, quiet};

/// The owner hears about the end of the Claude sign-in this long before it.
pub const WARN_BEFORE: u64 = 7 * 24 * 60 * 60;

/// How long a check may take. Without a network `gh` can hang.
const PATIENCE: Duration = Duration::from_secs(20);

/// What the owner signs in to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Account {
    Github,
    Claude,
}

/// The state of the Claude sign-in, as [`crate::machine::Machine::signed_in`] takes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignIn {
    /// Why no session can run.
    pub problem: Option<Problem>,
    /// When it ends, in Unix seconds, once that is less than [`WARN_BEFORE`] away.
    pub ends: Option<u64>,
}

/// What a call gives once it is awaited. Unlike with `async fn`, a trait with such calls can be
/// used as `dyn`.
pub type Later<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Tools: Send + Sync + 'static {
    /// The login `gh` is signed in as, or why GitHub cannot be used.
    fn github(&self) -> Later<'_, Result<String, Problem>>;

    fn claude(&self) -> Later<'_, SignIn>;

    /// Opens the tool's own sign-in in a terminal window. It does not wait for the owner: the
    /// next check sees whether they are through.
    fn sign_in(&self, account: Account) -> Later<'_, anyhow::Result<()>>;

    /// The project of a folder, see [`folder::resolve`].
    fn folder<'a>(&'a self, folder: &'a Path) -> Later<'a, Folder>;

    /// What became of the place of a project that is open: its checkout is gone, or its drive
    /// is nearly full. Asked again and again, so it starts no program.
    fn place<'a>(&'a self, checkout: &'a Path) -> Later<'a, Option<Problem>>;

    /// The `bash.exe` of Git for Windows.
    fn git_bash(&self) -> Result<PathBuf, Problem>;

    /// Shows a folder in Explorer, or in VS Code.
    fn show<'a>(&'a self, folder: &'a Path, editor: bool) -> Later<'a, anyhow::Result<()>>;
}

/// The programs on this PC's `PATH`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PcTools;

impl Tools for PcTools {
    fn github(&self) -> Later<'_, Result<String, Problem>> {
        // Unlike `gh auth status` it tells a sign-in that ended from a network that is down.
        const WHO: [&str; 6] = ["api", "user", "--hostname", "github.com", "--jq", ".login"];
        Box::pin(async { login(run(Path::new("gh"), &WHO).await) })
    }

    fn claude(&self) -> Later<'_, SignIn> {
        Box::pin(async {
            let ran = match find_claude() {
                Some(program) => run(&program, &["auth", "status"]).await,
                None => Ran::Missing,
            };
            claude_sign_in(ran, now_unix())
        })
    }

    fn sign_in(&self, account: Account) -> Later<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let status = quiet::command("cmd")
                .raw_arg(terminal_line(account))
                // `cmd` would otherwise take a `gh.exe` or `claude.exe` in the working directory.
                .env("NoDefaultCurrentDirectoryInExePath", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .context("cannot open a terminal")?;
            if !status.success() {
                bail!("cannot open a terminal ({status})");
            }
            Ok(())
        })
    }

    fn folder<'a>(&'a self, folder: &'a Path) -> Later<'a, Folder> {
        Box::pin(folder::resolve(folder))
    }

    fn place<'a>(&'a self, checkout: &'a Path) -> Later<'a, Option<Problem>> {
        let checkout = checkout.to_owned();
        // A drive on the network can take its time.
        let look = move || {
            if checkout.is_dir() {
                home::disk_problem(&checkout)
            } else {
                Some(folder::gone(&checkout))
            }
        };
        Box::pin(async { tokio::task::spawn_blocking(look).await.ok().flatten() })
    }

    fn git_bash(&self) -> Result<PathBuf, Problem> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let programs = ["ProgramFiles", "ProgramW6432"].map(std::env::var_os);
        let own = std::env::var_os("LOCALAPPDATA").map(|data| Path::new(&data).join("Programs"));
        let programs = programs.into_iter().flatten().map(PathBuf::from).chain(own);
        find_git_bash(&path, programs).ok_or_else(git_bash_missing)
    }

    fn show<'a>(&'a self, folder: &'a Path, editor: bool) -> Later<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if !folder.is_dir() {
                bail!("The folder {} is gone", folder.display());
            }
            let program = if editor {
                let path = std::env::var_os("PATH").unwrap_or_default();
                find_on(&path, &["code.cmd", "code.exe"])
                    .context("VS Code is not here: its `code` command is not on the PATH")?
            } else {
                PathBuf::from("explorer")
            };
            // In quotes: Explorer takes a comma for the end of the path otherwise. It says 1 also
            // when it worked, so nobody waits for either of the two.
            let mut command = quiet::command(program);
            if editor {
                command.arg(folder);
            } else {
                command.raw_arg(format!("\"{}\"", folder.display()));
            }
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| format!("Windows cannot show {}", folder.display()))?;
            Ok(())
        })
    }
}

/// The first of the `names` in the first folder of `path` that has one.
fn find_on(path: &OsStr, names: &[&str]) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|folder| folder.is_absolute())
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
        .find(|program| program.is_file())
}

/// Git Bash belongs to the `git` on the `path`, which stands in `cmd`, `bin` or `mingw64\bin` of
/// its installation. Without one it is looked for where the installer puts it. The `bash.exe` in
/// `System32` is another thing: it starts Linux.
fn find_git_bash(path: &OsStr, programs: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    let with_git = std::env::split_paths(path).filter(|folder| folder.join("git.exe").is_file());
    let beside_git = with_git.flat_map(|folder| {
        let above = folder.ancestors().skip(1).take(2);
        let bin = above.map(|above| above.join("bin").join("bash.exe"));
        // Scoop puts what starts both into one folder.
        [folder.join("bash.exe")]
            .into_iter()
            .chain(bin)
            .collect::<Vec<_>>()
    });
    let installed = programs.map(|programs| programs.join("Git").join("bin").join("bash.exe"));
    beside_git.chain(installed).find(|bash| bash.is_file())
}

fn git_bash_missing() -> Problem {
    Problem {
        kind: ProblemKind::NoGit,
        text: "Git Bash is missing: install Git for Windows from git-scm.com, then try again."
            .to_owned(),
        fix: Some(Fix::Retry),
    }
}

/// `claude.exe`, or the `claude.cmd` that npm installs, in the first folder of `PATH` that has
/// one.
pub fn find_claude() -> Option<PathBuf> {
    find_on(&std::env::var_os("PATH")?, &["claude.exe", "claude.cmd"])
}

pub fn claude_missing() -> Problem {
    Problem {
        kind: ProblemKind::ClaudeMissing,
        text: "Claude Code is missing: install it from claude.com/claude-code, then start \
               afterhours again."
            .to_owned(),
        fix: None,
    }
}

pub fn claude_signed_out() -> Problem {
    Problem {
        kind: ProblemKind::ClaudeSignedOut,
        text: "Claude is signed out.".to_owned(),
        fix: Some(Fix::SignInClaude),
    }
}

/// The account is on hold, or its organisation does not let it use Claude Code.
pub fn claude_refuses_the_account() -> Problem {
    Problem {
        kind: ProblemKind::ClaudeSignedOut,
        text: "Claude does not accept your account. Sign in again, or look on claude.ai what is \
               wrong with it."
            .to_owned(),
        fix: Some(Fix::SignInClaude),
    }
}

pub fn claude_offline() -> Problem {
    Problem {
        kind: ProblemKind::Offline,
        text: "Claude cannot be reached. The work goes on by itself as soon as it can.".to_owned(),
        fix: Some(Fix::Retry),
    }
}

pub fn github_signed_out() -> Problem {
    Problem {
        kind: ProblemKind::GhSignedOut,
        text: "GitHub is signed out.".to_owned(),
        fix: Some(Fix::SignInGithub),
    }
}

pub fn github_offline() -> Problem {
    Problem {
        kind: ProblemKind::Offline,
        text: "GitHub cannot be reached. The work goes on by itself as soon as it can.".to_owned(),
        fix: Some(Fix::Retry),
    }
}

fn gh_missing() -> Problem {
    Problem {
        kind: ProblemKind::GhMissing,
        text: "The GitHub CLI (gh) is missing: install it from cli.github.com, then start \
               afterhours again."
            .to_owned(),
        fix: None,
    }
}

/// How a check ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ran {
    /// The program is not there.
    Missing,
    /// It did not start or did not end in time; the text says which.
    Stuck(String),
    Ended {
        code: Option<i32>,
        out: String,
        err: String,
    },
}

async fn run(program: &Path, args: &[&str]) -> Ran {
    run_within(PATIENCE, program, args).await
}

async fn run_within(patience: Duration, program: &Path, args: &[&str]) -> Ran {
    let mut command = quiet::command(program);
    command.args(args).stdin(Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout(patience, command.output()).await {
        Ok(Ok(output)) => Ran::Ended {
            code: output.status.code(),
            out: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            err: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        },
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => Ran::Missing,
        Ok(Err(error)) => Ran::Stuck(error.to_string()),
        Err(_) => Ran::Stuck(format!("no answer within {} s", patience.as_secs())),
    }
}

/// Reads `gh api user --jq .login`. `gh` ends with 4 when it has no sign-in at all, and with 1
/// when GitHub refuses the one it has or does not answer.
fn login(ran: Ran) -> Result<String, Problem> {
    let said = match ran {
        Ran::Missing => return Err(gh_missing()),
        Ran::Ended {
            code: Some(0), out, ..
        } if !out.is_empty() => return Ok(out),
        Ran::Ended { code: Some(4), .. } => return Err(github_signed_out()),
        Ran::Ended { err, .. } if err.contains("HTTP 401") => return Err(github_signed_out()),
        Ran::Ended { err, .. } => err,
        Ran::Stuck(why) => why,
    };
    tracing::warn!("gh cannot say who is signed in: {said}");
    Err(github_offline())
}

/// The part of `claude auth status` that matters here.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthStatus {
    logged_in: bool,
    /// A time such as `2027-01-04T10:38:27.079Z`; null for a sign-in that does not end.
    #[serde(default)]
    login_expires_at: serde_json::Value,
}

/// Reads `claude auth status`. An answer it cannot read is no problem: a changed `claude` must
/// not stop all work, and a session that cannot run says so itself.
fn claude_sign_in(ran: Ran, now: u64) -> SignIn {
    let said = match ran {
        Ran::Missing => {
            return SignIn {
                problem: Some(claude_missing()),
                ends: None,
            };
        }
        Ran::Stuck(why) => why,
        Ran::Ended { out, err, .. } => {
            // Notices may stand before and after the object.
            let object = out.find('{').map_or("", |start| &out[start..]);
            let mut values = serde_json::Deserializer::from_str(object).into_iter();
            match values.next() {
                Some(Ok(AuthStatus {
                    logged_in: false, ..
                })) => {
                    return SignIn {
                        problem: Some(claude_signed_out()),
                        ends: None,
                    };
                }
                Some(Ok(status)) => {
                    let ends = status.login_expires_at.as_str().and_then(unix_seconds);
                    return SignIn {
                        problem: None,
                        ends: ends.filter(|ends| *ends < now + WARN_BEFORE),
                    };
                }
                Some(Err(_)) | None => format!("{out} {err}"),
            }
        }
    };
    tracing::warn!(
        "claude does not say whether it is signed in: {}",
        said.trim()
    );
    SignIn::default()
}

/// The Unix seconds of a UTC time such as `2027-01-04T10:38:27.079Z`, as GitHub and `claude`
/// write them.
pub fn unix_seconds(time: &str) -> Option<u64> {
    let (date, clock) = time.strip_suffix('Z')?.split_once('T')?;
    let numbers = |text: &str, by: char| -> Option<[u64; 3]> {
        let parts: Result<Vec<u64>, _> = text.split(by).map(str::parse).collect();
        parts.ok()?.try_into().ok()
    };
    let [year, month, day] = numbers(date, '-')?;
    let [hour, minute, second] = numbers(clock.split('.').next()?, ':')?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Years that begin in March end with the leap day, and each month's first day follows from
    // the lengths 31, 30, 31, 30, 31.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day - 1;
    // From 1 March of year 0 to 1 January 1970.
    let days = days - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60 + second)
}

/// `cmd`'s arguments that open a sign-in. `start` gives it a window of its own, which closes
/// when it worked and otherwise stays, so the owner can read why.
fn terminal_line(account: Account) -> String {
    let login = match account {
        Account::Github => "gh auth login --hostname github.com --web",
        Account::Claude => "claude auth login",
    };
    format!("/d /s /c \"start \"afterhours\" cmd /d /s /c \"{login} || pause\"\"")
}

/// Answers for tests of what stands on [`Tools`].
#[cfg(test)]
pub mod fake {
    use std::collections::HashMap;
    use std::sync::{Mutex, MutexGuard};

    use super::*;

    #[derive(Debug)]
    pub struct FakeTools(Mutex<Pc>);

    #[derive(Debug)]
    struct Pc {
        github: Result<String, Problem>,
        claude: SignIn,
        /// A folder that is not in here is gone.
        folders: HashMap<PathBuf, Folder>,
        disk: Option<Problem>,
        git_bash: Result<PathBuf, Problem>,
        opened: Vec<Account>,
        shown: Vec<(PathBuf, bool)>,
        github_checks: u32,
        claude_checks: u32,
        /// How long `gh` takes.
        patience: Duration,
        /// How long `git` takes to say what a folder is.
        folder_takes: Duration,
        claude_takes: Duration,
    }

    impl FakeTools {
        /// Everything is there, and `gh` is signed in as `login`.
        pub fn signed_in(login: &str) -> Self {
            Self(Mutex::new(Pc {
                github: Ok(login.to_owned()),
                claude: SignIn::default(),
                folders: HashMap::new(),
                disk: None,
                git_bash: Ok(PathBuf::from("bash.exe")),
                opened: Vec::new(),
                shown: Vec::new(),
                github_checks: 0,
                claude_checks: 0,
                patience: Duration::ZERO,
                folder_takes: Duration::ZERO,
                claude_takes: Duration::ZERO,
            }))
        }

        fn pc(&self) -> MutexGuard<'_, Pc> {
            self.0.lock().unwrap()
        }

        pub fn set_github(&self, answer: Result<String, Problem>) {
            self.pc().github = answer;
        }

        pub fn set_github_takes(&self, time: Duration) {
            self.pc().patience = time;
        }

        pub fn set_folder_takes(&self, time: Duration) {
            self.pc().folder_takes = time;
        }

        pub fn set_claude_takes(&self, time: Duration) {
            self.pc().claude_takes = time;
        }

        pub fn set_claude(&self, answer: SignIn) {
            self.pc().claude = answer;
        }

        /// From now on `folder` is a checkout of `repo`, at `folder` itself.
        pub fn add_checkout(&self, folder: &str, repo: &str) {
            self.add_folder(folder, folder, Ok(repo.to_owned()));
        }

        /// From now on `folder` leads to `path` and what is there.
        pub fn add_folder(&self, folder: &str, path: &str, repo: Result<String, Problem>) {
            let path = path.into();
            self.pc()
                .folders
                .insert(folder.into(), Folder { path, repo });
        }

        pub fn remove_folder(&self, folder: &str) {
            self.pc().folders.remove(Path::new(folder));
        }

        pub fn set_disk(&self, problem: Option<Problem>) {
            self.pc().disk = problem;
        }

        pub fn set_git_bash(&self, answer: Result<PathBuf, Problem>) {
            self.pc().git_bash = answer;
        }

        /// The sign-in windows that were opened, in order.
        pub fn opened(&self) -> Vec<Account> {
            self.pc().opened.clone()
        }

        /// The folders that were shown, and whether in VS Code.
        pub fn shown(&self) -> Vec<(PathBuf, bool)> {
            self.pc().shown.clone()
        }

        pub fn github_checks(&self) -> u32 {
            self.pc().github_checks
        }

        pub fn claude_checks(&self) -> u32 {
            self.pc().claude_checks
        }
    }

    impl Tools for FakeTools {
        fn github(&self) -> Later<'_, Result<String, Problem>> {
            self.pc().github_checks += 1;
            let time = self.pc().patience;
            Box::pin(async move {
                tokio::time::sleep(time).await;
                self.pc().github.clone()
            })
        }

        fn claude(&self) -> Later<'_, SignIn> {
            self.pc().claude_checks += 1;
            let time = self.pc().claude_takes;
            Box::pin(async move {
                tokio::time::sleep(time).await;
                self.pc().claude.clone()
            })
        }

        fn sign_in(&self, account: Account) -> Later<'_, anyhow::Result<()>> {
            self.pc().opened.push(account);
            Box::pin(async { Ok(()) })
        }

        fn folder<'a>(&'a self, folder: &'a Path) -> Later<'a, Folder> {
            let found = self.pc().folders.get(folder).cloned();
            let gone = || Folder {
                path: folder.to_owned(),
                repo: Err(folder::gone(folder)),
            };
            let found = found.unwrap_or_else(gone);
            let time = self.pc().folder_takes;
            Box::pin(async move {
                tokio::time::sleep(time).await;
                found
            })
        }

        fn place<'a>(&'a self, checkout: &'a Path) -> Later<'a, Option<Problem>> {
            let pc = self.pc();
            let problem = if pc.folders.contains_key(checkout) {
                pc.disk.clone()
            } else {
                Some(folder::gone(checkout))
            };
            Box::pin(async { problem })
        }

        fn git_bash(&self) -> Result<PathBuf, Problem> {
            self.pc().git_bash.clone()
        }

        fn show<'a>(&'a self, folder: &'a Path, editor: bool) -> Later<'a, anyhow::Result<()>> {
            self.pc().shown.push((folder.to_owned(), editor));
            Box::pin(async { Ok(()) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `claude auth status` of 2.1.353, signed in. Everything personal is made up.
    const SIGNED_IN: &str = r#"{
  "loggedIn": true,
  "authMethod": "claude.ai",
  "apiProvider": "firstParty",
  "analyticsDisabled": false,
  "projectsDirectory": "C:\\Users\\me\\.claude\\projects",
  "configDirectory": "C:\\Users\\me\\.claude",
  "loginExpiresAt": "2027-01-04T10:38:27.079Z",
  "consoleProfileSignInOffered": true,
  "email": "me@example.com",
  "orgId": "00000000-0000-0000-0000-000000000000",
  "orgName": "Me",
  "subscriptionType": "pro",
  "storedClaudeAiLogin": true,
  "planTier": "pro",
  "storedLoginOrganizationUuid": "00000000-0000-0000-0000-000000000000"
}"#;

    /// The same with an empty configuration folder. It ends with 1.
    const SIGNED_OUT: &str = r#"{
  "loggedIn": false,
  "authMethod": "none",
  "apiProvider": "firstParty",
  "analyticsDisabled": false,
  "projectsDirectory": "C:\\Users\\me\\.claude\\projects",
  "configDirectory": "C:\\Users\\me\\.claude",
  "loginExpiresAt": null,
  "consoleProfileSignInOffered": true
}"#;

    /// 2027-01-04T10:38:27Z.
    const ENDS: u64 = 1_799_059_107;
    const DAY: u64 = 24 * 60 * 60;

    fn ended(code: i32, out: &str, err: &str) -> Ran {
        Ran::Ended {
            code: Some(code),
            out: out.to_owned(),
            err: err.to_owned(),
        }
    }

    #[test]
    fn gh_says_who_is_signed_in() {
        assert_eq!(login(ended(0, "me", "")), Ok("me".to_owned()));
    }

    /// Recorded from gh 2.96.0.
    #[test]
    fn each_failure_of_gh_has_its_own_problem() {
        let none = "To get started with GitHub CLI, please run:  gh auth login\nAlternatively, \
                    populate the GH_TOKEN environment variable with a GitHub API authentication \
                    token.";
        assert_eq!(login(ended(4, "", none)), Err(github_signed_out()));
        let refused = "gh: Bad credentials (HTTP 401)";
        let body = r#"{ "message": "Bad credentials", "status": "401" }"#;
        assert_eq!(login(ended(1, body, refused)), Err(github_signed_out()));
        let down = "Get \"https://api.github.com/user\": proxyconnect tcp: dial tcp 127.0.0.1:9: \
                    connectex: No connection could be made because the target machine actively \
                    refused it.";
        assert_eq!(login(ended(1, "", down)), Err(github_offline()));
        assert_eq!(
            login(ended(1, "", "gh: Bad Gateway (HTTP 502)")),
            Err(github_offline())
        );
        assert_eq!(
            login(Ran::Stuck("no answer within 20 s".to_owned())),
            Err(github_offline())
        );
        let missing = login(Ran::Missing).unwrap_err();
        assert_eq!((missing.kind, missing.fix), (ProblemKind::GhMissing, None));
    }

    #[test]
    fn a_claude_sign_in_that_ends_within_a_week_is_told() {
        let sign_in = |now| claude_sign_in(ended(0, SIGNED_IN, ""), now);
        assert_eq!(sign_in(ENDS - 7 * DAY), SignIn::default());
        let soon = SignIn {
            problem: None,
            ends: Some(ENDS),
        };
        assert_eq!(sign_in(ENDS - 7 * DAY + 1), soon);
        assert_eq!(sign_in(ENDS + DAY), soon, "claude still calls it signed in");
        let noticed = format!("A new version is there.\n{SIGNED_IN}\nSee {{x}}");
        assert_eq!(claude_sign_in(ended(0, &noticed, ""), ENDS), soon);
    }

    #[test]
    fn claude_signed_out_or_missing_is_a_problem() {
        let signed_out = claude_sign_in(ended(1, SIGNED_OUT, ""), ENDS);
        assert_eq!(signed_out.problem, Some(claude_signed_out()));
        assert_eq!(signed_out.ends, None);
        let missing = claude_sign_in(Ran::Missing, ENDS);
        assert_eq!(missing.problem, Some(claude_missing()));
    }

    #[test]
    fn an_answer_of_claude_that_cannot_be_read_holds_nothing_up() {
        for ran in [
            ended(1, "", "error: unknown command 'auth'"),
            ended(0, "Signed in as me", ""),
            ended(0, r#"{ "loggedIn": "yes" }"#, ""),
            Ran::Stuck("no answer within 20 s".to_owned()),
        ] {
            assert_eq!(
                claude_sign_in(ran.clone(), ENDS),
                SignIn::default(),
                "{ran:?}"
            );
        }
    }

    #[test]
    fn a_time_gives_its_unix_seconds() {
        for (time, seconds) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2000-02-29T23:59:59Z", 951_868_799),
            ("2000-03-01T00:00:00.5Z", 951_868_800),
            ("2026-12-31T00:00:00Z", 1_798_675_200),
            ("2027-01-04T10:38:27.079Z", ENDS),
        ] {
            assert_eq!(unix_seconds(time), Some(seconds), "{time}");
        }
        for wrong in [
            "",
            "2027-01-04",
            "2027-13-04T10:38:27Z",
            "2027-01-04T10:38Z",
        ] {
            assert_eq!(unix_seconds(wrong), None, "{wrong}");
        }
        assert_eq!(unix_seconds("2027-01-04T10:38:27+01:00"), None);
    }

    #[test]
    fn a_sign_in_opens_in_a_window_that_stays_when_it_failed() {
        assert_eq!(
            terminal_line(Account::Claude),
            "/d /s /c \"start \"afterhours\" cmd /d /s /c \"claude auth login || pause\"\""
        );
        let github = terminal_line(Account::Github);
        assert!(github.contains("\"gh auth login --hostname github.com --web || pause\""));
    }

    #[tokio::test]
    async fn a_program_that_is_not_there_is_missing() {
        let program = Path::new("no-such-program-of-afterhours");
        assert_eq!(run(program, &[]).await, Ran::Missing);
    }

    #[tokio::test]
    async fn what_a_program_prints_and_its_code_are_read() {
        let args = ["/d", "/c", "echo out& echo err>&2& exit 4"];
        assert_eq!(run(Path::new("cmd"), &args).await, ended(4, "out", "err"));
    }

    #[tokio::test]
    async fn a_program_that_hangs_is_given_up() {
        let (ping, args) = (Path::new("ping"), ["-n", "60", "127.0.0.1"]);
        let ran = run_within(Duration::from_millis(300), ping, &args).await;
        assert!(matches!(ran, Ran::Stuck(_)), "{ran:?}");
    }

    #[test]
    fn git_bash_is_found_beside_the_git_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = |path: &str| {
            let file = dir.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "").unwrap();
            file
        };
        let on = |folders: &[&str]| {
            std::env::join_paths(folders.iter().map(|folder| dir.path().join(folder))).unwrap()
        };
        let programs = || [dir.path().join("Program Files")].into_iter();
        // The one of Windows starts Linux.
        file("System32/bash.exe");
        file("other/git.exe");
        assert_eq!(find_git_bash(&on(&["System32", "other"]), programs()), None);
        let installed = file("Program Files/Git/bin/bash.exe");
        let found = find_git_bash(&on(&["System32", "other"]), programs());
        assert_eq!(found, Some(installed));

        let bash = file("tools/Git/bin/bash.exe");
        for git in ["cmd", "mingw64/bin", "bin"] {
            file(&format!("tools/Git/{git}/git.exe"));
            let path = on(&["System32", &format!("tools/Git/{git}")]);
            let found = find_git_bash(&path, programs()).unwrap();
            assert!(found.ends_with("bin/bash.exe"), "{git}: {found:?}");
            assert!(found.starts_with(dir.path().join("tools")), "{found:?}");
        }
        assert!(bash.is_file());
        let shim = file("scoop/shims/bash.exe");
        file("scoop/shims/git.exe");
        assert_eq!(find_git_bash(&on(&["scoop/shims"]), programs()), Some(shim));
    }

    #[tokio::test]
    async fn a_checkout_that_is_gone_is_told_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("engine");
        assert_eq!(PcTools.place(&gone).await, Some(folder::gone(&gone)));
        assert!(PcTools.show(&gone, false).await.is_err());
        let place = PcTools.place(dir.path()).await;
        assert_eq!(place, home::disk_problem(dir.path()));
    }

    /// Asks the owner's own `gh` and `claude`: `cargo test -- --ignored tools_of_this_pc`.
    #[tokio::test]
    #[ignore = "asks the gh and claude of this PC"]
    async fn the_tools_of_this_pc_answer() {
        assert!(PcTools.github().await.is_ok());
        assert_eq!(PcTools.claude().await.problem, None);
    }
}
