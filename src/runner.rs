//! Runs one `claude -p --output-format stream-json` session per step in the issue's worktree:
//! writes the transcript, records the session id, enforces the hard timeout with a Windows
//! Job Object (closing it kills the whole process tree) and resumes with `--resume`.
//!
//! The pipeline depends on the [`Runner`] trait only. [`ClaudeRunner`] is the real one;
//! tests use [`fake::FakeRunner`] and never start `claude`. What an [`Outcome`] means on
//! GitHub, and waiting for a usage limit to reset, is the per-issue steps' job.

use std::{
    ffi::OsString,
    future::Future,
    io,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, watch},
};

use crate::{quiet, tools, transcript};

/// How often the runner looks how much of a session's time is over.
const SLICE: Duration = Duration::from_secs(60);
/// How long the runner keeps reading a session's output after its process tree ended.
const DRAIN: Duration = Duration::from_secs(10);
/// How much of `claude`'s stderr a failed outcome keeps.
const STDERR_TAIL: usize = 4000;
/// How long a tool call shows before the next one takes its place.
const NOW_SHOWS: Duration = Duration::from_secs(1);
/// The longest text of a tool call, in characters.
const LONG_NOW: usize = 60;

/// One session to start, or to resume.
#[derive(Debug, Clone)]
pub struct RunSpec {
    /// The issue's worktree: the session's working directory.
    pub cwd: PathBuf,
    /// The first message of this turn.
    pub prompt: String,
    /// The owner's words in `prompt`, shown in the transcript as theirs.
    pub says: Vec<String>,
    /// Takes the owner's messages while the session works on this turn.
    pub inbox: Inbox,
    /// Passed as `--plugin-dir`: the skills the session may use.
    pub plugin_dir: PathBuf,
    /// The repository's default branch, which the session must not push to.
    pub default_branch: String,
    /// Where the stream goes, line by line; see [`transcript::path`]. Appended to.
    pub transcript: PathBuf,
    /// The hard timeout: when it passes, the whole process tree is ended.
    pub timeout: Duration,
    /// Ends the session early when the owner asks.
    pub kill: KillSignal,
    /// Hears what the session says while it runs.
    pub feed: Feed,
    /// What has to be on GitHub before the session may end; `None` lets it end freely.
    pub contract: Option<Contract>,
}

/// An implement session ends with an open PR from `branch`, or with a question on `issue`. The
/// plugin's `Stop` hook (`plugin/hooks/exit-contract.sh`) holds it until then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contract {
    pub issue: u64,
    pub branch: String,
}

/// What a running session tells beside its transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    /// The tool it calls now, such as `Edit forces.cppm`. At most one comes a second, always
    /// the last one.
    Now(String),
    /// The share of the plan's five hours and of its week that is used, 0 to 100, as far as
    /// `claude` said.
    Used {
        five_hours: Option<f32>,
        week: Option<f32>,
    },
    /// The assistant said something or called a tool, so `claude` works. Comes once.
    Spoke,
}

/// Takes the [`News`] of a session. The default one drops them.
#[derive(Clone, Default)]
pub struct Feed(Option<Arc<dyn Fn(News) + Send + Sync>>);

impl Feed {
    pub fn new(take: impl Fn(News) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(take)))
    }

    pub fn say(&self, news: News) {
        if let Some(take) = &self.0 {
            take(news);
        }
    }
}

impl std::fmt::Debug for Feed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Feed")
    }
}

/// A message from the owner to a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    /// The owner's words, as the transcript shows them.
    pub words: String,
    /// What the session reads.
    pub prompt: String,
}

/// The way to a session that runs. It reads a message at its next step, and every message
/// that got in before the end of its turn is answered.
#[derive(Debug, Clone)]
pub struct Inbox(Arc<Mutex<Ends>>);

#[derive(Debug)]
struct Ends {
    /// `None` once the session takes no more.
    to: Option<mpsc::UnboundedSender<Said>>,
    from: Option<mpsc::UnboundedReceiver<Said>>,
}

impl Default for Inbox {
    fn default() -> Self {
        let (to, from) = mpsc::unbounded_channel();
        Self(Arc::new(Mutex::new(Ends {
            to: Some(to),
            from: Some(from),
        })))
    }
}

impl Inbox {
    /// `false` when the session takes no more messages.
    pub fn send(&self, said: Said) -> bool {
        let ends = self.0.lock().expect("inbox lock poisoned");
        ends.to.as_ref().is_some_and(|to| to.send(said).is_ok())
    }

    /// Takes no more; the reader still gets what is in it.
    fn close(&self) {
        self.0.lock().expect("inbox lock poisoned").to = None;
    }

    /// The reading end, for the one session it belongs to.
    fn read(&self) -> Option<mpsc::UnboundedReceiver<Said>> {
        self.0.lock().expect("inbox lock poisoned").from.take()
    }
}

/// How a session ended, with its id once `claude` reported one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub session_id: Option<String>,
    pub end: End,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// Exit code 0 and a successful result; `result` has the last message of each of its turns,
    /// and `last` only that of the last one.
    /// `cut` says that it did not exit by itself: something that it had started, such as a server
    /// or a command it waited for, still ran when the timeout passed.
    Completed {
        result: String,
        last: String,
        cut: bool,
    },
    /// A non-zero exit, an error result or no result at all (a blocked permission in auto
    /// mode ends here too).
    Failed {
        exit_code: Option<i32>,
        error: String,
        /// What `claude` itself said about it, if it did.
        said: Option<ClaudeError>,
    },
    /// The hard timeout passed.
    TimedOut,
    /// The usage limit was hit; `resets_at` is a Unix time in seconds, when `claude` said.
    UsageLimit { resets_at: Option<u64> },
    /// A kill request ended it.
    Killed,
}

/// Why a session could not go on, as `claude` said it in its stream. Never what only stands in
/// its stderr: anything can stand there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeError {
    /// Its words, such as "API Error: 500 Internal server error".
    pub text: String,
    /// The category of a failed request, such as `server_error` or `authentication_failed`.
    pub category: Option<String>,
    /// The HTTP status of a failed request, when there was an answer at all.
    pub status: Option<u16>,
}

/// Starts and resumes `claude` sessions.
pub trait Runner: Send + Sync + 'static {
    /// Starts a new session. An error means it could not start at all.
    fn run(&self, spec: RunSpec) -> impl Future<Output = anyhow::Result<Outcome>> + Send;

    /// Continues session `session_id` with `spec.prompt`.
    fn resume(
        &self,
        session_id: &str,
        spec: RunSpec,
    ) -> impl Future<Output = anyhow::Result<Outcome>> + Send;

    /// Whether a session can go on in this worktree. `Err` says why not.
    fn can_resume_in(&self, _cwd: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    /// Opens a session in a terminal window on this PC, for the owner to talk to it there.
    /// Returns once the window is closed.
    fn open_terminal(&self, terminal: Terminal) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// A session to open in a window. The fields it shares with [`RunSpec`] mean the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    pub session_id: String,
    pub cwd: PathBuf,
    pub plugin_dir: PathBuf,
    pub default_branch: String,
}

/// What no session may do, whatever the owner's own settings allow: merge a PR, push by force,
/// and push to the default branch. Claude Code takes a rule that denies before any that allows,
/// and an allowed command before its own judgement of it.
///
/// The rules go by the text of a command, so they stop what a session would type, not one that
/// is out to get around them. GitHub's protection of the default branch does not stop that one
/// either where the owner may bypass it: sessions work with the owner's login.
fn denied(default_branch: &str) -> Vec<String> {
    let push_to = [
        format!("* {default_branch}"),
        format!("* {default_branch} *"),
        format!("*:{default_branch}"),
        format!("*:{default_branch} *"),
        format!("*refs/heads/{default_branch}"),
        format!("*refs/heads/{default_branch} *"),
    ];
    // `--force` covers `--force-with-lease`; a plus before a branch forces that one. The last two
    // push every branch.
    let more = ["*--force*", "-f*", "* -f*", "* +*", "*--all*", "*--mirror*"];
    let pushes: Vec<String> = more.map(str::to_owned).into_iter().chain(push_to).collect();
    // Not `git * push`: a commit message may speak of a push to the default branch.
    let pushes = ["git push", "git -C * push", "git -c * push"]
        .into_iter()
        .flat_map(|git| pushes.iter().map(move |rest| format!("{git} {rest}")));
    let merges = [
        "gh pr merge *",
        "gh -R * pr merge *",
        "gh pr -R * merge *",
        "gh pr --repo * merge *",
        "gh api *pulls/*/merge*",
        "gh api */merges*",
        "gh api *mergePullRequest*",
        "gh api *PullRequestAutoMerge*",
    ];
    // Reading the branch by the API is fine.
    let moves = [
        format!("gh api *PATCH*git/refs/heads/{default_branch}*"),
        format!("gh api *git/refs/heads/{default_branch}*PATCH*"),
    ];
    let merges = merges.map(str::to_owned).into_iter().chain(moves);
    let both = |command| ["Bash", "PowerShell"].map(|tool| format!("{tool}({command})"));
    merges.chain(pushes).flat_map(both).collect()
}

/// The owner's side of a kill request.
#[derive(Debug, Clone)]
pub struct KillSwitch(Arc<watch::Sender<bool>>);

impl Default for KillSwitch {
    fn default() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }
}

impl KillSwitch {
    pub fn kill(&self) {
        self.0.send_replace(true);
    }

    pub fn signal(&self) -> KillSignal {
        KillSignal(Some(self.0.subscribe()))
    }
}

/// The session's side of a kill request.
#[derive(Debug, Clone)]
pub struct KillSignal(Option<watch::Receiver<bool>>);

impl KillSignal {
    /// A signal that never fires.
    pub fn never() -> Self {
        Self(None)
    }

    pub fn is_requested(&self) -> bool {
        self.0.as_ref().is_some_and(|signal| *signal.borrow())
    }

    /// Resolves once a kill is requested; never when the switch is gone.
    pub async fn requested(&mut self) {
        if let Some(signal) = &mut self.0
            && signal.wait_for(|kill| *kill).await.is_ok()
        {
            return;
        }
        std::future::pending().await
    }
}

/// The real runner: `claude -p --input-format stream-json --output-format stream-json
/// --verbose --include-hook-events --permission-mode auto --plugin-dir <dir>` in the worktree, one
/// Job Object per session. Its stdin stays open until the turn's result, for the owner's messages.
///
/// It looks for `claude` before every session: the owner may install or move it meanwhile. A
/// `.cmd` shim is fine: Rust runs it through `cmd.exe`, and the job holds its children.
#[derive(Debug, Clone)]
pub struct ClaudeRunner {
    find: fn() -> Option<PathBuf>,
}

impl Default for ClaudeRunner {
    fn default() -> Self {
        Self {
            find: tools::find_claude,
        }
    }
}

/// Keeps `claude` from calling a session that finished an error because auto mode's safety check
/// gave no answer for one of its actions, such as when it timed out. The session went on without
/// that action and says itself what it could not do.
const UNCHECKED_IS_NO_ERROR: (&str, &str) = ("CLAUDE_CODE_DISABLE_UNCHECKED_ACTIONS_ERROR", "1");

/// Keeps the connectors of the owner's Claude account, such as Gmail and Google Calendar, out of
/// sessions that nobody watches: those read issues and comments that strangers may have written.
/// MCP servers that a project or the owner set up for Claude Code stay. A session in a terminal
/// keeps its connectors, since the owner sits in front of it.
const NO_CONNECTORS: (&str, &str) = ("ENABLE_CLAUDEAI_MCP_SERVERS", "false");

/// Keeps a session from running a command in the background. `claude -p` waits for such a command
/// after the session's last turn, up to 2 hours, so one that never ends costs the whole step, and no
/// setting shortens that wait. With this one, a command that reaches its timeout is stopped instead
/// of moved to the background. A session in a terminal keeps the background, since the owner sits in
/// front of it.
const NO_BACKGROUND: (&str, &str) = ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1");

/// The longest `timeout` a session can give one command, in milliseconds: 45 minutes, where Claude
/// Code allows 10. A full build and its tests, one after the other, need about 30. A command that
/// hangs for all of it still leaves the session more than half of its step. The skills name it.
pub(crate) const LONGEST_COMMAND: (&str, &str) = ("BASH_MAX_TIMEOUT_MS", "2700000");

/// Tell the plugin's `Stop` hook which [`Contract`] the session has. Without them it does nothing,
/// as in the owner's own sessions and in a terminal.
pub(crate) const CONTRACT_ISSUE: &str = "AFTERHOURS_ISSUE";
pub(crate) const CONTRACT_BRANCH: &str = "AFTERHOURS_BRANCH";

impl ClaudeRunner {
    /// Without it the error is the one of a program that is not there.
    fn program(&self) -> anyhow::Result<PathBuf> {
        let missing = || io::Error::new(io::ErrorKind::NotFound, "Claude Code is not installed");
        Ok((self.find)().ok_or_else(missing)?)
    }

    async fn session(&self, resume: Option<&str>, spec: RunSpec) -> anyhow::Result<Outcome> {
        // A new one's worktree was just made; an old one's may be gone since.
        if resume.is_some() {
            there(&spec.cwd)?;
        }
        let program = self.program()?;
        let session = run_process(
            claude_command(&program, &spec, resume),
            Some(Input {
                prompt: spec.prompt,
                says: spec.says,
                inbox: spec.inbox,
                feed: spec.feed,
            }),
            &spec.transcript,
            spec.timeout,
            spec.kill,
        )
        .await
        .with_context(|| format!("cannot run {}", program.display()))?;
        Ok(session.outcome())
    }
}

impl Runner for ClaudeRunner {
    async fn run(&self, spec: RunSpec) -> anyhow::Result<Outcome> {
        self.session(None, spec).await
    }

    async fn resume(&self, session_id: &str, spec: RunSpec) -> anyhow::Result<Outcome> {
        self.session(Some(session_id), spec).await
    }

    fn can_resume_in(&self, cwd: &Path) -> anyhow::Result<()> {
        there(cwd)
    }

    async fn open_terminal(&self, terminal: Terminal) -> anyhow::Result<()> {
        there(&terminal.cwd)?;
        let mut command = window(&self.program()?, &terminal)?;
        let status = command.status().await.context("cannot open a terminal")?;
        if !status.success() {
            tracing::info!(
                session_id = terminal.session_id,
                ?status,
                "the session's terminal is closed"
            );
        }
        Ok(())
    }
}

fn there(worktree: &Path) -> anyhow::Result<()> {
    if !worktree.is_dir() {
        bail!("the worktree {} is gone", worktree.display());
    }
    Ok(())
}

/// The command that opens the session in a window of its own and waits for it. `start` gives
/// the window its own console, whatever afterhours' input and output are.
#[cfg(windows)]
fn window(program: &Path, terminal: &Terminal) -> anyhow::Result<Command> {
    let line = terminal_line(program, terminal)?;
    let mut command = quiet::command("cmd");
    command
        .raw_arg(line)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

#[cfg(not(windows))]
fn window(_: &Path, _: &Terminal) -> anyhow::Result<Command> {
    bail!("a session opens in a terminal on Windows only")
}

/// `cmd`'s arguments for [`window`]. In quotes, `cmd` takes only `"` and `%` as its own.
#[cfg_attr(not(windows), allow(dead_code))]
fn terminal_line(program: &Path, terminal: &Terminal) -> anyhow::Result<String> {
    let quoted = |text: &str| {
        if text.contains(['"', '%', '\r', '\n']) {
            bail!("cannot open a terminal with {text:?}");
        }
        Ok(format!("\"{}\"", text.trim_end_matches('\\')))
    };
    let path = |path: &Path| quoted(&path.to_string_lossy().replace('/', "\\"));
    let mut claude = format!(
        "{} --resume {} --permission-mode auto --plugin-dir {} --disallowedTools",
        path(program)?,
        quoted(&terminal.session_id)?,
        path(&terminal.plugin_dir)?,
    );
    for rule in denied(&terminal.default_branch) {
        claude.push(' ');
        claude.push_str(&quoted(&rule)?);
    }
    // `start` gives a batch file to a `cmd /k` that takes the wrong quotes away and stays open.
    let batch = program
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    let claude = if batch {
        format!("cmd /d /s /c \"{claude}\"")
    } else {
        claude
    };
    let cwd = path(&terminal.cwd)?;
    Ok(format!(
        "/d /s /c \"start \"afterhours\" /wait /d {cwd} {claude}\""
    ))
}

fn claude_command(program: &Path, spec: &RunSpec, resume: Option<&str>) -> Command {
    let mut command = quiet::command(program);
    command
        .args(claude_args(spec, resume))
        .current_dir(&spec.cwd)
        .envs([
            UNCHECKED_IS_NO_ERROR,
            NO_CONNECTORS,
            NO_BACKGROUND,
            LONGEST_COMMAND,
        ]);
    if let Some(contract) = &spec.contract {
        command
            .env(CONTRACT_ISSUE, contract.issue.to_string())
            .env(CONTRACT_BRANCH, &contract.branch);
    }
    command
}

fn claude_args(spec: &RunSpec, resume: Option<&str>) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        // The transcript then shows each time the plugin's hook held the session.
        "--include-hook-events",
        "--permission-mode",
        "auto",
        "--plugin-dir",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    args.push(spec.plugin_dir.clone().into());
    if let Some(session_id) = resume {
        args.push("--resume".into());
        args.push(session_id.into());
    }
    // Last: it takes every argument after it as a rule.
    args.push("--disallowedTools".into());
    args.extend(denied(&spec.default_branch).into_iter().map(Into::into));
    args
}

/// How a plain command run by [`run_command`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandEnd {
    /// It exited; `stderr` is the tail of what it wrote there.
    Exited {
        code: Option<i32>,
        stderr: String,
    },
    TimedOut,
    Killed,
}

/// Runs a command that is not a session (a worktree's setup) the way sessions run: in its
/// own Job Object, ended with its whole process tree on the timeout or a kill. Its stdout is
/// appended to `log`.
pub async fn run_command(
    command: Command,
    log: &Path,
    timeout: Duration,
    kill: KillSignal,
) -> anyhow::Result<CommandEnd> {
    let session = run_process(command, None, log, timeout, kill).await?;
    Ok(match session.end {
        ProcessEnd::Exited(code) => CommandEnd::Exited {
            code,
            stderr: session.stderr,
        },
        ProcessEnd::TimedOut => CommandEnd::TimedOut,
        ProcessEnd::Killed => CommandEnd::Killed,
    })
}

/// How a command run by [`output_of`] ended.
#[derive(Debug)]
pub enum Written {
    /// It exited; with all that it wrote.
    Exited(Output),
    /// It wrote nothing for too long.
    Silent,
    Killed,
}

/// Runs a short command (git) in its own Job Object and returns what it wrote. The command ends
/// with everything it started when it writes nothing for `patience`, on a kill, and when nobody
/// waits for it any more, so also with afterhours itself.
pub async fn output_of(
    mut command: Command,
    patience: Duration,
    mut kill: KillSignal,
) -> anyhow::Result<Written> {
    /// The patience is counted in parts: while the PC sleeps, only one of them passes.
    const PARTS: u32 = 20;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(job::CREATION_FLAGS);
    let job = job::Job::new().context("cannot create a job object")?;
    let mut child = command.spawn()?;
    job.adopt(&child)
        .context("cannot put the process into its job object")?;

    let mut stdout = child.stdout.take().context("no stdout pipe")?;
    let mut stderr = child.stderr.take().context("no stderr pipe")?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (mut out_open, mut err_open) = (true, true);
    let mut status = None;
    let mut silent = 0;
    let end = loop {
        if let Some(status) = status
            && !out_open
            && !err_open
        {
            return Ok(Written::Exited(Output {
                status,
                stdout: out,
                stderr: err,
            }));
        }
        tokio::select! {
            read = stdout.read_buf(&mut out), if out_open => {
                out_open = read.is_ok_and(|bytes| bytes > 0);
                silent = 0;
            }
            read = stderr.read_buf(&mut err), if err_open => {
                err_open = read.is_ok_and(|bytes| bytes > 0);
                silent = 0;
            }
            exited = child.wait(), if status.is_none() => {
                status = Some(exited?);
                // What it left behind would keep the pipes open.
                job.terminate();
            }
            () = kill.requested() => break Written::Killed,
            () = tokio::time::sleep(patience / PARTS) => {
                silent += 1;
                if silent == PARTS {
                    break Written::Silent;
                }
            }
        }
    };
    job.terminate();
    let _ = child.start_kill();
    let _ = child.wait().await;
    Ok(end)
}

/// How the process ended, before its output is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessEnd {
    Exited(Option<i32>),
    TimedOut,
    Killed,
}

/// A finished session: how its process ended, what its stream said and its stderr's tail.
#[derive(Debug)]
struct Session {
    end: ProcessEnd,
    stream: StreamParser,
    stderr: String,
}

impl Session {
    fn outcome(self) -> Outcome {
        Outcome {
            session_id: self.stream.session_id.clone(),
            end: classify(self.end, &self.stream, &self.stderr),
        }
    }
}

/// What a session gets on its stdin, and who hears what it says meanwhile.
struct Input {
    prompt: String,
    says: Vec<String>,
    inbox: Inbox,
    feed: Feed,
}

/// Starts `command` inside a new job, writes its stdout to `transcript` and parses it, and
/// ends the job when the process exits, the timeout passes or a kill is requested. Ending
/// the job always, also after a normal exit, leaves no process of the session behind.
async fn run_process(
    mut command: Command,
    input: Option<Input>,
    transcript: &Path,
    timeout: Duration,
    mut kill: KillSignal,
) -> anyhow::Result<Session> {
    if kill.is_requested() {
        return Ok(Session {
            end: ProcessEnd::Killed,
            stream: StreamParser::default(),
            stderr: String::new(),
        });
    }
    if let Some(dir) = transcript.parent() {
        fs::create_dir_all(dir)
            .await
            .with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(transcript)
        .await
        .with_context(|| format!("cannot open {}", transcript.display()))?;

    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(job::CREATION_FLAGS);

    let job = job::Job::new().context("cannot create a job object")?;
    let mut child = command.spawn()?;
    if let Err(error) = job.adopt(&child) {
        let _ = child.start_kill();
        return Err(error).context("cannot put the process into its job object");
    }

    let inbox = input.as_ref().map(|input| input.inbox.clone());
    let feed = input.as_ref().map(|input| input.feed.clone());
    if let (Some(input), Some(pipe)) = (input, child.stdin.take()) {
        tokio::spawn(write_messages(pipe, input, transcript.to_owned()));
    }
    let stream = Arc::new(Mutex::new(StreamParser::default()));
    let stdout = child.stdout.take().context("no stdout pipe")?;
    let reader = read_stream(
        stdout,
        file,
        stream.clone(),
        inbox.clone(),
        feed.unwrap_or_default(),
    );
    let reader = tokio::spawn(reader);
    let stderr = Arc::new(Mutex::new(String::new()));
    let stderr_pipe = child.stderr.take().context("no stderr pipe")?;
    let stderr_reader = tokio::spawn(read_tail(stderr_pipe, stderr.clone()));

    let end = tokio::select! {
        status = child.wait() => ProcessEnd::Exited(status?.code()),
        () = awake_for(timeout) => ProcessEnd::TimedOut,
        () = kill.requested() => ProcessEnd::Killed,
    };
    if let Some(inbox) = &inbox {
        inbox.close();
    }
    job.terminate();
    if !matches!(end, ProcessEnd::Exited(_)) {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    // With the tree ended the pipes close; the drain limit only guards against a process
    // that escaped (outside Windows, where there is no job).
    let _ = tokio::time::timeout(DRAIN, reader).await;
    let _ = tokio::time::timeout(DRAIN, stderr_reader).await;
    drop(job);

    let stream = std::mem::take(&mut *stream.lock().unwrap());
    let stderr = std::mem::take(&mut *stderr.lock().unwrap());
    Ok(Session {
        end,
        stream,
        stderr,
    })
}

/// Resolves after this much time in which the PC was awake: its clock goes on while it sleeps,
/// but the session does not.
async fn awake_for(mut left: Duration) {
    while !left.is_zero() {
        let slice = left.min(SLICE);
        let began = tokio::time::Instant::now();
        tokio::time::sleep(slice).await;
        left = left.saturating_sub(began.elapsed().min(2 * SLICE));
    }
}

/// Writes the prompt and then each message of the owner to the session, until the inbox is
/// closed: `claude` answers all it got and exits when its stdin ends.
async fn write_messages(mut pipe: impl AsyncWrite + Unpin, input: Input, transcript: PathBuf) {
    let mut messages = input.inbox.read();
    for words in &input.says {
        show_owner(&transcript, words).await;
    }
    // A session that exits without reading its prompt is reported by its outcome.
    let mut written = pipe.write_all(user_line(&input.prompt).as_bytes()).await;
    while let Some(messages) = &mut messages
        && written.is_ok()
        && let Some(said) = messages.recv().await
    {
        show_owner(&transcript, &said.words).await;
        written = pipe.write_all(user_line(&said.prompt).as_bytes()).await;
    }
}

/// A user message as a line of `claude`'s stream-json input.
fn user_line(text: &str) -> String {
    let message = json!({"type": "user", "message": {"role": "user", "content": text}});
    format!("{message}\n")
}

async fn show_owner(path: &Path, words: &str) {
    if let Err(error) = transcript::append(path, transcript::OWNER, words).await {
        tracing::warn!("cannot write the owner's words to the transcript: {error}");
    }
}

async fn read_stream(
    stdout: impl AsyncRead + Unpin,
    mut file: fs::File,
    stream: Arc<Mutex<StreamParser>>,
    inbox: Option<Inbox>,
    feed: Feed,
) {
    let (now, mut latest) = watch::channel(String::new());
    // The last call of a burst shows too, a moment later.
    let show = async {
        while latest.changed().await.is_ok() {
            let text = latest.borrow_and_update().clone();
            feed.say(News::Now(text));
            tokio::time::sleep(NOW_SHOWS).await;
        }
        std::future::pending().await
    };
    let read = read_lines(stdout, &mut file, stream, inbox, |news| match news {
        News::Now(text) => {
            now.send_replace(text);
        }
        other => feed.say(other),
    });
    tokio::select! {
        () = read => {}
        () = show => {}
    }
    let _ = file.flush().await;
}

/// Writes each line of the stream to the transcript and reads it.
async fn read_lines(
    stdout: impl AsyncRead + Unpin,
    file: &mut fs::File,
    stream: Arc<Mutex<StreamParser>>,
    inbox: Option<Inbox>,
    tell: impl Fn(News),
) {
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut writing = true;
    let mut spoke = false;
    loop {
        line.clear();
        match stdout.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if writing && let Err(error) = file.write_all(&line).await {
            tracing::warn!("cannot write the transcript: {error}");
            writing = false;
        }
        let mut stream = stream.lock().unwrap();
        for news in stream.line(&String::from_utf8_lossy(&line)) {
            if news != News::Spoke || !std::mem::replace(&mut spoke, true) {
                tell(news);
            }
        }
        // The turn is over. What got in before this is still answered.
        if let Some(inbox) = &inbox
            && stream.result.is_some()
        {
            inbox.close();
        }
    }
}

async fn read_tail(stderr: impl AsyncRead + Unpin, tail: Arc<Mutex<String>>) {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        match stderr.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let mut tail = tail.lock().unwrap();
        tail.push_str(&String::from_utf8_lossy(&line));
        if tail.len() > STDERR_TAIL {
            let mut cut = tail.len() - STDERR_TAIL;
            while !tail.is_char_boundary(cut) {
                cut += 1;
            }
            tail.drain(..cut);
        }
    }
}

/// What a `stream-json` transcript says, read line by line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StreamParser {
    pub session_id: Option<String>,
    pub result: Option<ResultLine>,
    /// The last message of each turn that ended well. A turn may follow the one that has the
    /// answer: something the session had started ends, or the owner wrote in the last moment.
    pub answers: Vec<String>,
    /// Set when the usage limit was hit.
    pub usage_limit: Option<UsageLimit>,
    /// The last error it told about, unless the session went on after it.
    pub error: Option<ClaudeError>,
    /// An agent that the session started went on after the result: the session waits for it.
    pub agents_work: bool,
}

/// The `result` line that ends a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultLine {
    pub subtype: String,
    pub is_error: bool,
    pub result: Option<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageLimit {
    pub resets_at: Option<u64>,
}

impl StreamParser {
    /// Reads one line, and says what is new in it. Lines that are not JSON objects are skipped.
    pub fn line(&mut self, line: &str) -> Vec<News> {
        let Ok(event @ Value::Object(_)) = serde_json::from_str::<Value>(line.trim()) else {
            return Vec::new();
        };
        if let Some(id) = ["session_id", "sessionId"]
            .iter()
            .find_map(|key| event.get(*key).and_then(Value::as_str))
            .filter(|id| !id.is_empty())
        {
            self.session_id = Some(id.to_owned());
        }

        // `stream-json` reports the limit state in `rate_limit_event` lines; an API error
        // message carries the same object in `apiErrorParams` (see tests/fixtures).
        let rate_limit = match event.get("type").and_then(Value::as_str) {
            Some("rate_limit_event") => event.get("rate_limit_info"),
            _ => event.pointer("/apiErrorParams/rate_limit_info"),
        };
        let rejected = rate_limit
            .and_then(|info| info.get("status"))
            .and_then(Value::as_str)
            == Some("rejected");
        let limit_error =
            event.get("apiError").and_then(Value::as_str) == Some("usage_limit_reached");
        if rejected || limit_error {
            let resets_at = rate_limit
                .and_then(|info| info.get("resetsAt"))
                .and_then(Value::as_u64);
            self.usage_limit = Some(UsageLimit {
                resets_at: resets_at.or(self.usage_limit.and_then(|limit| limit.resets_at)),
            });
        }

        // Sub-agents have errors, too, but only the session's own ones end it.
        if event["type"] == "assistant" && is_sub_agents(&event) {
            self.agents_work = self.result.is_some();
        } else if is_error_message(&event) {
            let text = message_text(&event).unwrap_or_default();
            if text.starts_with(HIT_LIMIT) && self.usage_limit.is_none() {
                self.usage_limit = Some(UsageLimit { resets_at: None });
            }
            self.error = Some(ClaudeError {
                text,
                category: string(&event, "error"),
                status: http_status(&event["apiErrorStatus"]),
            });
            self.result = None;
        } else if is_assistants(&event) {
            // It went on: the last error did not stop it, and the last result is over.
            self.error = None;
            self.result = None;
        }

        if event.get("type").and_then(Value::as_str) == Some("result") {
            self.agents_work = false;
            let is_error = event["is_error"] == true || is_never_checked(&event);
            let result = string(&event, "result");
            let answer = result.clone().filter(|text| !is_error && !text.is_empty());
            self.answers.extend(answer);
            self.result = Some(ResultLine {
                subtype: string(&event, "subtype").unwrap_or_default(),
                is_error,
                result,
                errors: event
                    .get("errors")
                    .and_then(Value::as_array)
                    .map(|errors| {
                        errors
                            .iter()
                            .filter_map(|error| error.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
            });
            if let Some(text) = self.failure() {
                let error = self.error.get_or_insert_default();
                if error.text.is_empty() {
                    error.text = text;
                }
                error.status = error.status.or(http_status(&event["api_error_status"]));
            }
        }
        news(&event)
    }

    /// The best description of why the session failed.
    fn failure(&self) -> Option<String> {
        if let Some(result) = &self.result {
            if !result.errors.is_empty() {
                return Some(result.errors.join("; "));
            }
            if result.is_error
                && let Some(text) = result.result.as_ref().filter(|text| !text.is_empty())
            {
                return Some(text.clone());
            }
        }
        let text = self.error.as_ref().map(|error| error.text.clone());
        text.filter(|text| !text.is_empty())
    }
}

/// How Claude Code begins what it says about a limit of the plan or of the spending.
const HIT_LIMIT: &str = "You've hit your ";

/// Whether auto mode's safety check does not run in this session at all. Then it could do next to
/// nothing, however well it ended.
fn is_never_checked(result: &Value) -> bool {
    let denials = result["permission_denials"].as_array();
    let mut denials = denials.into_iter().flatten();
    denials.any(|denial| denial["auto_mode_unchecked"] == "no_check_in_session")
}

/// Whether the line is a message in which `claude` tells of an error. Its retries tell of one
/// too, but they are no messages.
fn is_error_message(event: &Value) -> bool {
    event["type"] == "assistant"
        && (event["isApiErrorMessage"] == true || event["error"].is_string())
}

/// Whether the line is a message of the assistant. `claude` writes some of its own as such.
fn is_assistants(event: &Value) -> bool {
    event["type"] == "assistant"
        && event["message"]["model"] != "<synthetic>"
        && !is_error_message(event)
}

/// Whether a message is a sub-agent's. A skill that the prompt names may run as a fork: its
/// messages are the session's own.
fn is_sub_agents(event: &Value) -> bool {
    let parent = event["parent_tool_use_id"].as_str();
    parent.is_some_and(|parent| !parent.starts_with("forked-command-"))
}

fn http_status(value: &Value) -> Option<u16> {
    value.as_u64().and_then(|status| u16::try_from(status).ok())
}

/// What a line of the stream tells beside the transcript.
fn news(event: &Value) -> Vec<News> {
    match event["type"].as_str() {
        Some("rate_limit_event") => {
            let share = |window: &str| {
                let used = &event["rate_limit_info"]["unifiedWindows"][window]["utilization"];
                #[allow(clippy::cast_possible_truncation)] // A share.
                used.as_f64().map(|used| (used * 100.0) as f32)
            };
            let (five_hours, week) = (share("five_hour"), share("seven_day"));
            let known = five_hours.is_some() || week.is_some();
            known
                .then_some(News::Used { five_hours, week })
                .into_iter()
                .collect()
        }
        Some("assistant") if is_assistants(event) => {
            let blocks = event["message"]["content"].as_array();
            let mut calls = blocks.into_iter().flatten().filter_map(tool_call);
            [News::Spoke]
                .into_iter()
                .chain(calls.next_back().map(News::Now))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// A tool call in a few words: `Edit forces.cppm`, `Bash cargo test`. A command goes by what the
/// session says it does, since it often begins with a `cd` and a long path.
fn tool_call(block: &Value) -> Option<String> {
    if block["type"] != "tool_use" {
        return None;
    }
    let name = block["name"].as_str()?;
    let input = &block["input"];
    let does = input["description"].as_str().map(str::trim);
    let text = match input["file_path"].as_str().or(input["path"].as_str()) {
        Some(path) => {
            let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
            format!("{name} {file}")
        }
        None => match does.filter(|does| input["command"].is_string() && !does.is_empty()) {
            Some(does) => does.to_owned(),
            None => format!("{name} {}", transcript::tool_argument(input)),
        },
    };
    Some(match text.char_indices().nth(LONG_NOW) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    })
}

fn string(event: &Value, key: &str) -> Option<String> {
    event.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn message_text(event: &Value) -> Option<String> {
    let text: Vec<&str> = event
        .get("message")?
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect();
    (!text.is_empty()).then(|| text.join("\n"))
}

/// The outcome rule: a kill wins; then a clean success; then the timeout; then the usage limit;
/// anything else failed.
fn classify(end: ProcessEnd, stream: &StreamParser, stderr: &str) -> End {
    let clean = match end {
        ProcessEnd::Killed => return End::Killed,
        // Its work is done, only something that it started kept it open, such as a server.
        ProcessEnd::TimedOut => !stream.agents_work,
        ProcessEnd::Exited(code) => code == Some(0),
    };
    if let Some(result) = &stream.result
        && clean
        && !result.is_error
        && result.subtype == "success"
    {
        return End::Completed {
            result: stream.answers.join("\n\n"),
            last: stream.answers.last().cloned().unwrap_or_default(),
            cut: end == ProcessEnd::TimedOut,
        };
    }
    let ProcessEnd::Exited(exit_code) = end else {
        return End::TimedOut;
    };
    if let Some(limit) = stream.usage_limit {
        return End::UsageLimit {
            resets_at: limit.resets_at,
        };
    }
    let error = stream
        .failure()
        .or_else(|| {
            let stderr = stderr.trim();
            (!stderr.is_empty()).then(|| stderr.to_owned())
        })
        .unwrap_or_else(|| match &stream.result {
            Some(result) => format!("the session ended with result {:?}", result.subtype),
            None => "the session ended without a result".to_owned(),
        });
    End::Failed {
        exit_code,
        error,
        said: stream.error.clone(),
    }
}

/// One Windows Job Object per session, with kill-on-close: closing it, or afterhours dying,
/// ends `claude` and every process it started. The process starts suspended, joins the
/// job and only then runs, so no child escapes before the assignment.
#[cfg(windows)]
mod job {
    use std::{io, mem, ptr};

    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
            },
        },
    };

    pub const CREATION_FLAGS: u32 = CREATE_SUSPENDED | CREATE_NO_WINDOW;

    pub struct Job(HANDLE);

    // SAFETY: a job handle may be used and closed from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> io::Result<Self> {
            // SAFETY: the handle is checked and then owned by `Job`; `info` outlives the call.
            unsafe {
                let handle = CreateJobObjectW(ptr::null(), ptr::null());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let job = Self(handle);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(job)
            }
        }

        /// Puts the suspended `child` into the job, then lets it run.
        pub fn adopt(&self, child: &tokio::process::Child) -> io::Result<()> {
            let gone = || io::Error::other("the process has already exited");
            let process = child.raw_handle().ok_or_else(gone)?;
            let pid = child.id().ok_or_else(gone)?;
            // SAFETY: both handles are valid while `self` and `child` are alive.
            if unsafe { AssignProcessToJobObject(self.0, process) } == 0 {
                return Err(io::Error::last_os_error());
            }
            resume_threads(pid)
        }

        /// Ends every process in the job.
        pub fn terminate(&self) {
            // SAFETY: the handle is valid; failing (an empty job) is harmless.
            unsafe { TerminateJobObject(self.0, 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned and closed once; kill-on-close ends what is left.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Resumes the threads of a process started with `CREATE_SUSPENDED` (std does not hand
    /// out its main thread's handle).
    fn resume_threads(pid: u32) -> io::Result<()> {
        // SAFETY: every handle opened here is checked and closed; `entry` is sized as required.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry: THREADENTRY32 = mem::zeroed();
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut resumed = 0;
            let mut result = Ok(());
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if thread.is_null() {
                        result = Err(io::Error::last_os_error());
                    } else {
                        if ResumeThread(thread) == u32::MAX {
                            result = Err(io::Error::last_os_error());
                        } else {
                            resumed += 1;
                        }
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            result?;
            if resumed == 0 {
                return Err(io::Error::other(format!(
                    "no thread of process {pid} to resume"
                )));
            }
            Ok(())
        }
    }
}

/// Outside Windows there is no job: the runner ends the direct child only.
#[cfg(not(windows))]
mod job {
    use std::io;

    pub struct Job;

    impl Job {
        pub fn new() -> io::Result<Self> {
            Ok(Self)
        }

        pub fn adopt(&self, _child: &tokio::process::Child) -> io::Result<()> {
            Ok(())
        }

        pub fn terminate(&self) {}
    }
}

/// A [`Runner`] with scripted outcomes, for the pipeline's tests.
#[cfg(test)]
pub mod fake {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};

    use anyhow::anyhow;
    use tokio::sync::Notify;

    use super::*;

    /// One call the fake received.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Call {
        /// The session id for a resume, `None` for a new session.
        pub resume: Option<String>,
        pub cwd: PathBuf,
        pub prompt: String,
        pub says: Vec<String>,
        pub transcript: PathBuf,
        pub default_branch: String,
        pub contract: Option<Contract>,
    }

    /// What the session does to the world (GitHub, mostly) before it ends.
    pub type Effect = Box<dyn FnOnce() + Send>;

    /// One scripted answer.
    pub enum Script {
        /// End with this outcome.
        Outcome(Outcome),
        /// Run the effect, then end with the outcome.
        Then(Outcome, Effect),
        /// End with this outcome before the assistant said a word.
        Silent(Outcome),
        /// Run until the kill signal fires, then end as killed with this session id.
        UntilKilled { session_id: String },
        /// Run until the owner writes to it, then end with the outcome.
        UntilTold(Outcome),
    }

    /// Says what a call's session does.
    type Answers = Box<dyn Fn(&Call) -> Script + Send + Sync>;

    /// Answers each call with the next scripted answer, and records the calls.
    #[derive(Default)]
    pub struct FakeRunner {
        scripts: Mutex<VecDeque<Script>>,
        /// Answers once there is no script left.
        answers: Option<Answers>,
        calls: Mutex<Vec<Call>>,
        told: Mutex<Vec<String>>,
        terminals: Mutex<Vec<(String, PathBuf)>>,
        window: Notify,
        gone: AtomicBool,
    }

    impl FakeRunner {
        pub fn new(outcomes: impl IntoIterator<Item = Outcome>) -> Self {
            Self::scripted(outcomes.into_iter().map(Script::Outcome))
        }

        pub fn scripted(scripts: impl IntoIterator<Item = Script>) -> Self {
            Self {
                scripts: Mutex::new(scripts.into_iter().collect()),
                ..Self::default()
            }
        }

        /// Lets `answers` say what each session does.
        pub fn answering(answers: impl Fn(&Call) -> Script + Send + Sync + 'static) -> Self {
            Self {
                answers: Some(Box::new(answers)),
                ..Self::default()
            }
        }

        /// What the owner's messages to running sessions said to them.
        pub fn told(&self) -> Vec<String> {
            self.told.lock().unwrap().clone()
        }

        /// The sessions opened in a terminal, and where.
        pub fn terminals(&self) -> Vec<(String, PathBuf)> {
            self.terminals.lock().unwrap().clone()
        }

        /// Every worktree is gone.
        pub fn lose_worktrees(&self) {
            self.gone.store(true, Ordering::SeqCst);
        }

        /// The owner closes the terminal window.
        pub fn close_terminal(&self) {
            self.window.notify_one();
        }

        pub fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        async fn answer(&self, resume: Option<&str>, spec: RunSpec) -> anyhow::Result<Outcome> {
            let call = Call {
                resume: resume.map(str::to_owned),
                cwd: spec.cwd,
                prompt: spec.prompt,
                says: spec.says,
                transcript: spec.transcript,
                default_branch: spec.default_branch,
                contract: spec.contract,
            };
            self.calls.lock().unwrap().push(call.clone());
            let script = self.scripts.lock().unwrap().pop_front();
            let script = script.or_else(|| self.answers.as_ref().map(|answers| answers(&call)));
            if !matches!(script, Some(Script::Silent(_)) | None) {
                spec.feed.say(News::Spoke);
                spec.feed.say(News::Now("Edit forces.cppm".to_owned()));
            }
            match script {
                None => Err(anyhow!("the fake runner has no scripted outcome left")),
                Some(Script::Outcome(outcome) | Script::Silent(outcome)) => Ok(outcome),
                Some(Script::Then(outcome, effect)) => {
                    effect();
                    Ok(outcome)
                }
                Some(Script::UntilTold(outcome)) => {
                    let said = spec.inbox.read().unwrap().recv().await.unwrap();
                    self.told.lock().unwrap().push(said.prompt);
                    spec.inbox.close();
                    Ok(outcome)
                }
                Some(Script::UntilKilled { session_id }) => {
                    let mut kill = spec.kill;
                    kill.requested().await;
                    Ok(Outcome {
                        session_id: Some(session_id),
                        end: End::Killed,
                    })
                }
            }
        }
    }

    impl Runner for FakeRunner {
        async fn run(&self, spec: RunSpec) -> anyhow::Result<Outcome> {
            self.answer(None, spec).await
        }

        async fn resume(&self, session_id: &str, spec: RunSpec) -> anyhow::Result<Outcome> {
            self.answer(Some(session_id), spec).await
        }

        fn can_resume_in(&self, _: &Path) -> anyhow::Result<()> {
            if self.gone.load(Ordering::SeqCst) {
                bail!("the worktree is gone");
            }
            Ok(())
        }

        async fn open_terminal(&self, terminal: Terminal) -> anyhow::Result<()> {
            let opened = (terminal.session_id, terminal.cwd);
            self.terminals.lock().unwrap().push(opened);
            self.window.notified().await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;
    use fake::FakeRunner;

    fn parse(fixture: &str) -> StreamParser {
        let mut stream = StreamParser::default();
        for line in fixture.lines() {
            stream.line(line);
        }
        stream
    }

    const SUCCESS: &str = include_str!("../tests/fixtures/stream-json/success.jsonl");
    const ERROR_RESULT: &str = include_str!("../tests/fixtures/stream-json/error-result.jsonl");
    const USAGE_LIMIT: &str =
        include_str!("../tests/fixtures/stream-json/usage-limit-session-record.jsonl");
    const API_ERROR: &str = include_str!("../tests/fixtures/stream-json/api-error.jsonl");
    const HELD: &str = include_str!("../tests/fixtures/stream-json/held.jsonl");

    #[test]
    fn a_successful_session_completes_with_its_id_and_result() {
        let stream = parse(SUCCESS);
        assert_eq!(
            stream.session_id.as_deref(),
            Some("3c86ea86-f2f9-47f3-b53a-2b3aa693eb1f")
        );
        // The allowed `rate_limit_event` in the recording is not a limit.
        assert_eq!(stream.usage_limit, None);
        assert_eq!(
            classify(ProcessEnd::Exited(Some(0)), &stream, ""),
            End::Completed {
                result: "ok".to_owned(),
                last: "ok".to_owned(),
                cut: false,
            }
        );
    }

    #[test]
    fn an_error_result_fails_with_its_message() {
        let stream = parse(ERROR_RESULT);
        assert_eq!(
            stream.session_id.as_deref(),
            Some("00000000-0000-0000-0000-000000000000")
        );
        let words = "No conversation found with session ID: 00000000-0000-0000-0000-000000000000";
        assert_eq!(
            classify(ProcessEnd::Exited(Some(1)), &stream, "noise on stderr"),
            End::Failed {
                exit_code: Some(1),
                error: words.to_owned(),
                said: Some(ClaudeError {
                    text: words.to_owned(),
                    ..ClaudeError::default()
                })
            }
        );
    }

    #[test]
    fn the_usage_limit_carries_the_reset_time() {
        let stream = parse(USAGE_LIMIT);
        assert_eq!(
            stream.usage_limit,
            Some(UsageLimit {
                resets_at: Some(1792589400)
            })
        );
        assert_eq!(
            stream.error,
            Some(ClaudeError {
                text: "You've hit your session limit · resets 3:30pm (Europe/Berlin)".to_owned(),
                category: Some("rate_limit".to_owned()),
                status: Some(429)
            })
        );
        assert_eq!(
            classify(ProcessEnd::Exited(Some(1)), &stream, ""),
            End::UsageLimit {
                resets_at: Some(1792589400)
            }
        );
    }

    #[test]
    fn a_failure_carries_what_claude_itself_said_about_it() {
        let end = |stream: &StreamParser, stderr| match classify(
            ProcessEnd::Exited(Some(1)),
            stream,
            stderr,
        ) {
            End::Failed { error, said, .. } => (error, said),
            other => panic!("{other:?}"),
        };
        let (error, said) = end(&parse(API_ERROR), "noise on stderr");
        let words = "API Error: Repeated 529 Overloaded errors.";
        assert!(error.starts_with(words), "{error}");
        let said = said.unwrap();
        assert_eq!(said.text, error);
        assert_eq!(said.category.as_deref(), Some("overloaded"));
        assert_eq!(said.status, Some(529));

        // A retry is not the end yet, and stderr says nothing for sure.
        let retries = API_ERROR.lines().take(3).collect::<Vec<_>>().join("\n");
        let stderr = "API Error: 529 Overloaded";
        assert_eq!(end(&parse(&retries), stderr), (stderr.to_owned(), None));

        // A session that went on after the error did not end by it.
        let after = r#"{"type":"assistant","message":{"model":"claude","content":[]}}"#;
        let error = API_ERROR.lines().nth(3).unwrap();
        assert_eq!(parse(&format!("{error}\n{after}")).error, None);
        // A sub-agent's error is not the session's.
        let of_an_agent = error.replace(
            r#""parent_tool_use_id":null"#,
            r#""parent_tool_use_id":"toolu_1""#,
        );
        assert_eq!(parse(&of_an_agent).error, None);
    }

    #[test]
    fn a_limit_that_is_only_told_in_words_is_the_usage_limit() {
        let line = json!({"type": "assistant", "error": "rate_limit", "message": {"content":
            [{"type": "text", "text": "You've hit your weekly limit · resets Mon 12:00am"}]}});
        assert_eq!(
            classify(ProcessEnd::Exited(Some(1)), &parse(&line.to_string()), ""),
            End::UsageLimit { resets_at: None }
        );
    }

    #[test]
    fn a_line_says_how_much_of_the_plan_is_used() {
        let mut stream = StreamParser::default();
        let lines = SUCCESS
            .lines()
            .filter(|line| line.contains("rate_limit_event"));
        let news: Vec<News> = lines.flat_map(|line| stream.line(line)).collect();
        let used = |five_hours, week| News::Used { five_hours, week };
        assert_eq!(news[0], used(Some(11.0), Some(49.0)));
        let week = r#"{"type":"rate_limit_event","rate_limit_info":{"unifiedWindows":
            {"seven_day":{"utilization":0.5}}}}"#;
        assert_eq!(
            stream.line(&week.replace('\n', " ")),
            [used(None, Some(50.0))]
        );
        assert_eq!(stream.line(r#"{"type":"rate_limit_event"}"#), []);
    }

    #[test]
    fn a_line_says_which_tool_the_session_calls() {
        let call = |name: &str, input: Value| {
            let block = json!({"type": "tool_use", "name": name, "input": input});
            let said = json!({"type": "text", "text": "Now"});
            let message = json!({"model": "claude", "content": [said, block]});
            let line = json!({"type": "assistant", "message": message}).to_string();
            StreamParser::default().line(&line)
        };
        let shown = |news: &[News]| match news {
            [News::Spoke, News::Now(text)] => text.clone(),
            other => panic!("{other:?}"),
        };
        for path in [
            "C:\\repo\\src\\forces.cppm",
            "/repo/src/forces.cppm",
            "forces.cppm",
        ] {
            let news = call("Edit", json!({"file_path": path, "old_string": "a"}));
            assert_eq!(shown(&news), "Edit forces.cppm");
        }
        let test = call("Bash", json!({"command": "cargo test\n--lib"}));
        assert_eq!(shown(&test), "Bash cargo test --lib");
        let told = json!({"command": "cd C:/repo && cargo test", "description": "Run the tests"});
        assert_eq!(shown(&call("Bash", told)), "Run the tests");
        let untold = json!({"command": "cargo test", "description": " "});
        assert_eq!(shown(&call("Bash", untold)), "Bash cargo test");
        let agent = json!({"description": "Spec check", "prompt": "Read the diff"});
        assert!(shown(&call("Agent", agent)).starts_with("Agent "));
        let long = call("Bash", json!({"command": "ü".repeat(200)}));
        assert_eq!(shown(&long).chars().count(), 61);
    }

    #[test]
    fn claudes_own_errors_are_no_words_of_the_assistant() {
        let mut stream = StreamParser::default();
        for line in [
            r#"{"type":"assistant","message":{"model":"<synthetic>","content":[]}}"#,
            r#"{"type":"assistant","error":"authentication_failed","message":{"content":[]}}"#,
            r#"{"type":"system","subtype":"init"}"#,
        ] {
            assert_eq!(stream.line(line), [], "{line}");
        }
        let said = r#"{"type":"assistant","message":{"model":"claude","content":[]}}"#;
        assert_eq!(stream.line(said), [News::Spoke]);
    }

    #[tokio::test(start_paused = true)]
    async fn of_many_tool_calls_in_a_second_the_last_one_shows() {
        let dir = tempfile::tempdir().unwrap();
        let file = fs::File::create(dir.path().join("t.jsonl")).await.unwrap();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let feed = {
            let heard = Arc::clone(&heard);
            Feed::new(move |news| heard.lock().unwrap().push(news))
        };
        let (mut to, from) = tokio::io::duplex(4096);
        let reading = tokio::spawn(read_stream(from, file, Arc::default(), None, feed));
        let line = |name: &str| {
            let block = json!({"type": "tool_use", "name": name, "input": {"path": "x"}});
            format!(
                "{}\n",
                json!({"type": "assistant", "message": {"content": [block]}})
            )
        };
        for name in ["A", "B", "C"] {
            to.write_all(line(name).as_bytes()).await.unwrap();
        }
        tokio::time::sleep(NOW_SHOWS * 3).await;
        to.write_all(line("D").as_bytes()).await.unwrap();
        tokio::time::sleep(NOW_SHOWS / 2).await;
        drop(to);
        reading.await.unwrap();
        let heard = heard.lock().unwrap().clone();
        let now = |text: &str| News::Now(format!("{text} x"));
        assert_eq!(heard.iter().filter(|news| **news == News::Spoke).count(), 1);
        assert!(heard.len() <= 4, "{heard:?}");
        assert_eq!(heard[heard.len() - 2..], [now("C"), now("D")]);
    }

    #[test]
    fn a_rejected_rate_limit_event_is_the_usage_limit() {
        // The `rate_limit_event` of success.jsonl with the status of the limit record.
        let line = SUCCESS
            .lines()
            .find(|line| line.contains("rate_limit_event"))
            .unwrap()
            .replacen("\"status\":\"allowed\"", "\"status\":\"rejected\"", 1);
        let stream = parse(&line);
        assert_eq!(
            stream.usage_limit,
            Some(UsageLimit {
                resets_at: Some(1796584800)
            })
        );
    }

    #[test]
    fn a_clean_exit_without_a_result_or_a_non_zero_exit_fails() {
        let stream = parse(SUCCESS.lines().next().unwrap());
        assert_eq!(
            classify(ProcessEnd::Exited(Some(0)), &stream, ""),
            End::Failed {
                exit_code: Some(0),
                error: "the session ended without a result".to_owned(),
                said: None
            }
        );
        assert_eq!(
            classify(ProcessEnd::Exited(Some(3)), &parse(SUCCESS), ""),
            End::Failed {
                exit_code: Some(3),
                error: "the session ended with result \"success\"".to_owned(),
                said: None
            }
        );
        assert_eq!(
            classify(ProcessEnd::Exited(None), &StreamParser::default(), "boom\n"),
            End::Failed {
                exit_code: None,
                error: "boom".to_owned(),
                said: None
            }
        );
    }

    /// The driver looks there for the word that there was no review.
    #[test]
    fn a_result_has_what_the_session_said_at_the_end_of_each_turn() {
        let lines = [
            r#"{"type":"assistant","message":{"model":"claude","content":[{"type":"text","text":"Review not done: the skill was refused."}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Review not done: the skill was refused."}"#,
            r#"{"type":"assistant","message":{"model":"claude","content":[{"type":"text","text":"The test run ended, too."}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"The test run ended, too."}"#,
        ];
        assert_eq!(
            classify(ProcessEnd::Exited(Some(0)), &parse(&lines.join("\n")), ""),
            End::Completed {
                result: "Review not done: the skill was refused.\n\nThe test run ended, too."
                    .to_owned(),
                last: "The test run ended, too.".to_owned(),
                cut: false,
            }
        );
    }

    #[test]
    fn a_session_gets_no_connectors_and_does_not_fail_over_an_unchecked_action() {
        let spec = spec(PathBuf::from("t.jsonl"), KillSignal::never());
        let mut rules = [
            UNCHECKED_IS_NO_ERROR,
            NO_CONNECTORS,
            NO_BACKGROUND,
            LONGEST_COMMAND,
        ];
        rules.sort_unstable();
        for resume in [None, Some("a-session")] {
            let command = claude_command("claude.exe".as_ref(), &spec, resume);
            let set = command.as_std().get_envs();
            let set = set.filter_map(|(name, value)| Some((name.to_str()?, value?.to_str()?)));
            // `get_envs` sorts by name.
            assert_eq!(set.collect::<Vec<_>>(), rules, "{resume:?}");
        }
    }

    /// The first result closes the inbox and with it the session's stdin, so none may come before.
    #[test]
    fn a_session_that_the_hook_held_has_one_result_at_its_end() {
        let mut stream = StreamParser::default();
        let (before, last) = HELD.trim_end().rsplit_once('\n').unwrap();
        for line in before.lines() {
            stream.line(line);
            assert_eq!(stream.result, None, "{line}");
            assert_eq!(stream.error, None, "{line}");
        }
        stream.line(last);
        let said = "turn 2: I will go on later".to_owned();
        assert_eq!(
            classify(ProcessEnd::Exited(Some(0)), &stream, ""),
            End::Completed {
                result: said.clone(),
                last: said,
                cut: false,
            }
        );
    }

    /// The plugin's hook goes by them: it holds a session that has them and no other.
    #[test]
    fn only_a_session_with_a_contract_gets_its_issue_and_branch() {
        let mut spec = spec(PathBuf::from("t.jsonl"), KillSignal::never());
        for contract in [
            None,
            Some(Contract {
                issue: 31,
                branch: "feat/exit contract".to_owned(),
            }),
        ] {
            let expected = match contract {
                None => [None, None],
                Some(_) => [Some("31"), Some("feat/exit contract")],
            };
            spec.contract = contract;
            for resume in [None, Some("a-session")] {
                let command = claude_command("claude.exe".as_ref(), &spec, resume);
                let var = |name: &str| {
                    let mut set = command.as_std().get_envs();
                    set.find_map(|(key, value)| (key == name).then_some(value?.to_str()?))
                };
                let set = ["AFTERHOURS_ISSUE", "AFTERHOURS_BRANCH"].map(var);
                assert_eq!(set, expected, "{resume:?}");
            }
        }
    }

    /// As the documentation of Claude Code has it. Not recorded.
    #[test]
    fn a_session_whose_actions_nobody_checks_has_failed_however_it_ends() {
        let end = |why: &str| {
            let line = json!({
                "type": "result", "subtype": "success", "is_error": false, "result": "All good.",
                "permission_denials": [{"tool_name": "Bash", "auto_mode_unchecked": why}],
            });
            classify(ProcessEnd::Exited(Some(0)), &parse(&line.to_string()), "")
        };
        let one_action = end("no_verdict");
        assert!(
            matches!(one_action, End::Completed { .. }),
            "{one_action:?}"
        );
        let none_at_all = end("no_check_in_session");
        assert!(matches!(none_at_all, End::Failed { .. }), "{none_at_all:?}");
    }

    #[test]
    fn a_kill_wins_over_the_stream_and_a_timeout_over_all_but_a_success() {
        let end = |end, fixture| classify(end, &parse(fixture), "");
        assert_eq!(end(ProcessEnd::Killed, SUCCESS), End::Killed);
        assert!(matches!(
            end(ProcessEnd::TimedOut, SUCCESS),
            End::Completed { cut: true, .. }
        ));
        for fixture in ["", ERROR_RESULT, USAGE_LIMIT, API_ERROR] {
            assert_eq!(end(ProcessEnd::TimedOut, fixture), End::TimedOut);
        }
    }

    /// The end of something in the background starts another turn, also after a success.
    #[test]
    fn a_time_out_in_a_turn_after_the_result_is_a_time_out() {
        let first = r#"{"type":"result","subtype":"success","is_error":false,"result":"built"}"#;
        let agent = r#"{"type":"assistant","parent_tool_use_id":"toolu_1","message":{}}"#;
        let next = r#"{"type":"assistant","message":{"model":"claude","content":[]}}"#;
        let error = API_ERROR.lines().nth(3).unwrap();
        let last = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
        let done = |result: &str, cut| End::Completed {
            result: result.to_owned(),
            last: result.lines().last().unwrap().to_owned(),
            cut,
        };
        let end = |end, lines: &[&str]| classify(end, &parse(&lines.join("\n")), "");
        for on in [agent, next, error] {
            assert_eq!(end(ProcessEnd::TimedOut, &[first, on]), End::TimedOut);
            assert_eq!(
                end(ProcessEnd::TimedOut, &[first, on, last]),
                done("built\n\ndone", true)
            );
        }
        // `claude` waits for agents, but not for ever. Then it exits with what it has.
        let exit = ProcessEnd::Exited(Some(0));
        assert_eq!(end(exit, &[first, agent]), done("built", false));
        assert!(matches!(end(exit, &[first, next]), End::Failed { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn the_time_in_which_the_pc_slept_does_not_count() {
        let began = tokio::time::Instant::now();
        awake_for(Duration::from_secs(150)).await;
        assert_eq!(began.elapsed(), Duration::from_secs(150));

        // The clock jumps by eight hours in the middle of a minute.
        let left = tokio::spawn(awake_for(Duration::from_secs(2 * 3600)));
        tokio::time::sleep(Duration::from_secs(90)).await;
        tokio::time::advance(Duration::from_secs(8 * 3600)).await;
        let woke = tokio::time::Instant::now();
        left.await.unwrap();
        let after = woke.elapsed();
        assert!(
            after >= Duration::from_secs(2 * 3600 - 90 - 120),
            "{after:?}"
        );
        assert!(after <= Duration::from_secs(2 * 3600), "{after:?}");
    }

    #[test]
    fn garbage_lines_are_skipped() {
        let stream = parse("not json\n[1,2]\n\n");
        assert_eq!(stream, StreamParser::default());
    }

    fn spec(transcript: PathBuf, kill: KillSignal) -> RunSpec {
        RunSpec {
            cwd: PathBuf::from("C:/work/issue 3"),
            prompt: "/implement 3 auto".to_owned(),
            says: Vec::new(),
            inbox: Inbox::default(),
            plugin_dir: PathBuf::from("C:/after hours/plugin"),
            default_branch: "trunk".to_owned(),
            transcript,
            timeout: Duration::from_secs(5),
            kill,
            feed: Feed::default(),
            contract: None,
        }
    }

    #[test]
    fn claude_gets_the_stream_flags_and_resume() {
        let spec = spec(PathBuf::from("t.jsonl"), KillSignal::never());
        let args = |resume| {
            claude_args(&spec, resume)
                .into_iter()
                .map(|arg| arg.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        let new = args(None);
        let (flags, rules) = new.split_at(new.len() - denied("trunk").len());
        assert_eq!(
            flags.join(" "),
            "-p --input-format stream-json --output-format stream-json --verbose --include-hook-events \
             --permission-mode auto --plugin-dir C:/after hours/plugin --disallowedTools"
        );
        assert_eq!(rules, denied("trunk"));
        let resumed = args(Some("abc")).join(" ");
        assert!(
            resumed.contains(
                "--plugin-dir C:/after hours/plugin --resume abc --disallowedTools Bash("
            ),
            "{resumed}"
        );
    }

    /// Claude Code's own rule for a pattern: a `*` stands for any text, and one at the end that
    /// is the only one takes the space before it along.
    fn matches(pattern: &str, command: &str) -> bool {
        if let Some(bare) = pattern.strip_suffix(" *")
            && !bare.contains('*')
            && bare == command
        {
            return true;
        }
        let mut parts = pattern.split('*');
        let Some(mut rest) = command.strip_prefix(parts.next().unwrap()) else {
            return false;
        };
        let parts: Vec<&str> = parts.collect();
        let Some((last, middle)) = parts.split_last() else {
            return rest.is_empty();
        };
        for part in middle {
            let Some(at) = rest.find(part) else {
                return false;
            };
            rest = &rest[at + part.len()..];
        }
        rest.ends_with(last)
    }

    #[test]
    fn a_session_may_not_merge_a_pr_push_by_force_or_push_to_the_default_branch() {
        let rules = denied("trunk");
        let stops = |tool: &str, command: &str| {
            let patterns = rules.iter().filter_map(|rule| {
                let rule = rule.strip_prefix(tool)?;
                rule.strip_prefix('(')?.strip_suffix(')')
            });
            patterns.into_iter().any(|p| matches(p, command))
        };
        for tool in ["Bash", "PowerShell"] {
            for command in [
                "gh pr merge",
                "gh pr merge 12 --squash",
                "git push --force",
                "git push --force-with-lease origin feat/x",
                "git push origin feat/x --force",
                "git push -f",
                "git push -u -f origin feat/x",
                "git push origin feat/x -f",
                "git push origin +feat/x",
                "git push origin trunk",
                "git push -u origin trunk",
                "git push origin trunk --tags",
                "git push origin HEAD:trunk",
                "git push origin HEAD:trunk --no-verify",
                "git push origin HEAD:refs/heads/trunk",
                "git push origin --all",
                "git push --mirror origin",
                "git -C . push origin trunk",
                "git -C C:/repos/x.worktrees/feat-a push origin HEAD:trunk",
                "git -C libs/samples push origin 71e4241:trunk",
                "git -C libs/samples push --force-with-lease origin feat/x",
                "git -c core.longpaths=true push origin trunk",
                "gh -R o/r pr merge 12 --merge",
                "gh pr -R o/r merge 12",
                "gh pr --repo o/r merge 12",
                "gh api -X PUT repos/o/r/pulls/12/merge",
                "gh api repos/{owner}/{repo}/pulls/12/merge --method PUT",
                "gh api --method POST repos/o/r/merges -f base=trunk -f head=feat/x",
                "gh api graphql -f query='mutation { mergePullRequest(input: {}) { clientMutationId } }'",
                "gh api graphql -f query='mutation { enablePullRequestAutoMerge(input: {}) }'",
                "gh api -X PATCH repos/o/r/git/refs/heads/trunk -f sha=abc",
                "gh api repos/o/r/git/refs/heads/trunk --method PATCH -f sha=abc",
            ] {
                assert!(stops(tool, command), "{tool}: {command}");
            }
            for command in [
                "gh pr view 12",
                "gh pr create --base trunk",
                "git push",
                "git push -u origin feat/x",
                "git push --follow-tags origin feat/x",
                "git push origin HEAD:feat/trunk-lines",
                "git push origin feat/trunk",
                "git merge origin/trunk",
                "git fetch origin trunk",
                "git commit -m \"Say why a push to trunk is refused\"",
                "git commit -m \"$(cat <<'EOF'\nPush the menu to trunk\n\n+1 --force\nEOF\n)\"",
                "git -C C:/x diff origin/trunk...HEAD",
                "git -C C:/x push",
                "git -C C:/x push -u origin feat/trunk-menu",
                "git -C C:/x commit -m \"push the trunk menu\"",
                "gh api repos/o/r/git/refs/heads/trunk --jq .object.sha",
                "gh api repos/{owner}/{repo}/issues/5/dependencies/blocked_by --jq '.[]'",
                "gh api --method POST repos/{owner}/{repo}/pulls/9/reviews --input f.json",
                "gh api graphql -f id=x -f query='mutation { resolveReviewThread(input: {}) }'",
                "gh pr view 5 --json mergeable",
            ] {
                assert!(!stops(tool, command), "{tool}: {command}");
            }
        }
    }

    /// What a skill allows runs without Claude Code's own judgement of it.
    #[test]
    fn no_skill_allows_more_of_the_api_than_it_uses() {
        let mut used = 0;
        for name in ["implement", "review", "fix-ci", "finish"] {
            let file = crate::plugin::source_dir().join(format!("skills/{name}/SKILL.md"));
            let text = std::fs::read_to_string(file).unwrap();
            let allowed = text
                .lines()
                .find_map(|line| line.strip_prefix("allowed-tools: "));
            let allowed: Vec<&str> = allowed
                .unwrap()
                .split(", ")
                .filter_map(|rule| rule.strip_prefix("Bash(")?.strip_suffix(')'))
                .collect();
            let allows = |command: &str| allowed.iter().any(|rule| matches(rule, command));
            for command in [
                "gh api -X PUT repos/o/r/pulls/12/merge",
                "gh api --method POST repos/o/r/merges -f base=trunk -f head=feat/x",
                "gh api -X PATCH repos/o/r/git/refs/heads/trunk -f sha=abc",
                "gh api -X DELETE repos/o/r/branches/trunk/protection",
                "gh api graphql -f query='mutation { mergePullRequest(input: {}) { id } }'",
                "gh pr merge 12",
                "git -C libs/samples push origin 71e4241:trunk",
            ] {
                assert!(!allows(command), "{name}: {command}");
            }
            // The commands stand in the text as a block or between backticks.
            let (_, body) = text.split_once("\n---\n").unwrap();
            for command in body.split("gh api ").skip(1) {
                let end = command.find('`').unwrap_or(command.len());
                let command = format!("gh api {}", command[..end].trim());
                assert!(allows(&command), "{name}: {command}");
                used += 1;
            }
        }
        assert!(used >= 5, "it looked at {used} commands");
    }

    #[tokio::test]
    async fn the_fake_answers_in_order_and_records_calls() {
        let done = Outcome {
            session_id: Some("s1".to_owned()),
            end: End::Completed {
                result: "done".to_owned(),
                last: "done".to_owned(),
                cut: false,
            },
        };
        let limit = Outcome {
            session_id: Some("s1".to_owned()),
            end: End::UsageLimit { resets_at: None },
        };
        let runner = FakeRunner::new([limit.clone(), done.clone()]);
        let spec = spec(PathBuf::from("t.jsonl"), KillSignal::never());
        assert_eq!(runner.run(spec.clone()).await.unwrap(), limit);
        assert_eq!(runner.resume("s1", spec.clone()).await.unwrap(), done);
        assert!(runner.run(spec).await.is_err());
        let calls = runner.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].resume, None);
        assert_eq!(calls[1].resume.as_deref(), Some("s1"));
        assert_eq!(calls[1].prompt, "/implement 3 auto");
    }

    // The stand-in session: this test binary started again, as a child that starts a
    // grandchild and sleeps. Without the variable it is an ordinary, empty test.
    const STAND_IN: &str = "AFTERHOURS_STAND_IN";

    #[test]
    fn stand_in() {
        match env::var(STAND_IN).as_deref() {
            Ok("child") => {
                let mut grandchild = stand_in_command("grandchild").spawn().unwrap();
                println!(
                    "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"stand-in\",\
                     \"grandchild\":{}}}",
                    grandchild.id()
                );
                // Sleeps as long as the grandchild does.
                let _ = grandchild.wait();
            }
            Ok("chat") => {
                // Like claude: a turn takes in what came meanwhile, and the end of its input
                // ends the session once everything is answered.
                println!("{{\"type\":\"system\",\"session_id\":\"chat\"}}");
                let mut lines = std::io::stdin().lines();
                let mut heard = vec![lines.next().unwrap().unwrap()];
                heard.push(lines.next().unwrap().unwrap());
                println!("{{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"\"}}");
                heard.extend(lines.map(Result::unwrap));
                let said: Vec<String> = heard
                    .iter()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .map(|line| line["message"]["content"].as_str().unwrap().to_owned())
                    .collect();
                let result = json!({
                    "type": "result", "subtype": "success", "result": said.join("|")
                });
                println!("{result}");
            }
            Ok("server") => {
                // Its turn is over, but a server that it started keeps it open.
                println!(
                    "{{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"PR #7 is open\"}}"
                );
                std::thread::sleep(Duration::from_secs(120));
            }
            Ok("grandchild") => std::thread::sleep(Duration::from_secs(120)),
            _ => {}
        }
    }

    #[allow(clippy::disallowed_methods)] // The tests have a console.
    fn stand_in_command(role: &str) -> std::process::Command {
        let mut command = std::process::Command::new(env::current_exe().unwrap());
        command
            .args(["runner::tests::stand_in", "--exact", "--nocapture"])
            .env(STAND_IN, role);
        command
    }

    /// Runs the stand-in until its end and returns the session and the grandchild's pid; `None`
    /// when it ended before it could say that.
    async fn stand_in_session(
        transcript: &Path,
        timeout: Duration,
        kill: KillSignal,
    ) -> (Session, Option<u32>) {
        let command = Command::from(stand_in_command("child"));
        let session = run_process(command, None, transcript, timeout, kill)
            .await
            .unwrap();
        (session, grandchild_in(transcript))
    }

    fn grandchild_in(transcript: &Path) -> Option<u32> {
        let text = std::fs::read_to_string(transcript).ok()?;
        let mut lines = text.lines();
        let pid = lines.find_map(|line| {
            let line = serde_json::from_str::<Value>(line).ok()?;
            line["grandchild"].as_u64()
        })?;
        u32::try_from(pid).ok()
    }

    #[tokio::test]
    async fn a_running_session_takes_messages_until_its_turn_ends() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("implement-1.jsonl");
        let inbox = Inbox::default();
        let input = Input {
            prompt: "the prompt".to_owned(),
            says: vec!["first words".to_owned()],
            inbox: inbox.clone(),
            feed: Feed::default(),
        };
        let said = |words: &str| Said {
            words: words.to_owned(),
            prompt: format!("The owner: {words}"),
        };
        assert!(inbox.send(said("use \"tabs\"\nplease")));
        let session = run_process(
            Command::from(stand_in_command("chat")),
            Some(input),
            &transcript,
            Duration::from_secs(60),
            KillSignal::never(),
        )
        .await
        .unwrap();
        assert_eq!(
            session.outcome().end,
            End::Completed {
                result: "the prompt|The owner: use \"tabs\"\nplease".to_owned(),
                last: "the prompt|The owner: use \"tabs\"\nplease".to_owned(),
                cut: false,
            }
        );
        assert!(!inbox.send(said("too late")));
        let shown = std::fs::read_to_string(&transcript).unwrap();
        let owner = transcript::entries(&shown)
            .into_iter()
            .filter(|entry| entry.kind == crate::model::TranscriptKind::Owner)
            .map(|entry| entry.text);
        assert_eq!(
            owner.collect::<Vec<_>>(),
            ["first words", "use \"tabs\"\nplease"]
        );
    }

    #[tokio::test]
    async fn a_session_that_is_done_but_left_a_server_running_is_done() {
        let dir = tempfile::tempdir().unwrap();
        // On a busy PC the stand-in may need longer to get going.
        for seconds in [3, 15, 60] {
            let transcript = dir.path().join(format!("after-{seconds}.jsonl"));
            let session = run_process(
                Command::from(stand_in_command("server")),
                None,
                &transcript,
                Duration::from_secs(seconds),
                KillSignal::never(),
            )
            .await
            .unwrap();
            if session.stream.result.is_none() {
                continue;
            }
            assert_eq!(session.end, ProcessEnd::TimedOut);
            let result = "PR #7 is open".to_owned();
            let last = result.clone();
            let cut = true;
            assert_eq!(session.outcome().end, End::Completed { result, last, cut });
            return;
        }
        panic!("the stand-in never got going");
    }

    #[test]
    fn a_terminal_opens_the_session_in_its_worktree() {
        let line = |program: &str, cwd: &str| {
            let terminal = Terminal {
                session_id: "abc-1".to_owned(),
                cwd: PathBuf::from(cwd),
                plugin_dir: PathBuf::from("C:/data/plugin"),
                default_branch: "trunk".to_owned(),
            };
            terminal_line(Path::new(program), &terminal)
        };
        let rules: Vec<String> = denied("trunk")
            .iter()
            .map(|rule| format!("\"{rule}\""))
            .collect();
        let rules = rules.join(" ");
        assert!(rules.starts_with("\"Bash(gh pr merge *)\" \"PowerShell(gh pr merge *)\""));
        // `cmd` takes a line of 8191 characters, also from a `claude.cmd`.
        assert!(rules.len() < 6_000, "{} characters of rules", rules.len());
        assert_eq!(
            line("C:/Program Files/claude.exe", "C:/my work/feat-x & y").unwrap(),
            format!(
                "/d /s /c \"start \"afterhours\" /wait /d \"C:\\my work\\feat-x & y\" \
                 \"C:\\Program Files\\claude.exe\" --resume \"abc-1\" --permission-mode auto \
                 --plugin-dir \"C:\\data\\plugin\" --disallowedTools {rules}\""
            )
        );
        assert_eq!(
            line("C:/npm/claude.cmd", "C:/w").unwrap(),
            format!(
                "/d /s /c \"start \"afterhours\" /wait /d \"C:\\w\" cmd /d /s /c \"\"C:\\npm\\claude.cmd\" \
                 --resume \"abc-1\" --permission-mode auto --plugin-dir \"C:\\data\\plugin\" \
                 --disallowedTools {rules}\"\""
            )
        );
        let program = "C:/claude.exe";
        assert!(line(program, "C:/%PATH%").is_err(), "cmd would change it");
    }

    #[cfg(windows)]
    fn has_exited(pid: u32) -> bool {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, WAIT_OBJECT_0},
            System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
        };
        // SAFETY: the handle is checked and closed.
        unsafe {
            let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if process.is_null() {
                return true; // no such process any more
            }
            let exited = WaitForSingleObject(process, 10_000) == WAIT_OBJECT_0;
            CloseHandle(process);
            exited
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_timeout_ends_the_child_and_its_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        // On a busy PC the stand-in may need longer to get going.
        for seconds in [3, 15, 60] {
            let transcript = dir.path().join(format!("after-{seconds}.jsonl"));
            let timeout = Duration::from_secs(seconds);
            let started = std::time::Instant::now();
            let (session, grandchild) =
                stand_in_session(&transcript, timeout, KillSignal::never()).await;
            assert!(started.elapsed() < timeout + Duration::from_secs(60));
            let Some(grandchild) = grandchild else {
                continue;
            };
            let outcome = session.outcome();
            assert_eq!(outcome.end, End::TimedOut);
            assert_eq!(outcome.session_id.as_deref(), Some("stand-in"));
            assert!(
                has_exited(grandchild),
                "the grandchild survived the timeout"
            );
            return;
        }
        panic!("the stand-in never got going");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_kill_request_ends_the_child_and_its_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcripts/3/implement-1.jsonl");
        let switch = KillSwitch::default();
        tokio::spawn({
            let (killer, transcript) = (switch.clone(), transcript.clone());
            async move {
                while grandchild_in(&transcript).is_none() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                killer.kill();
            }
        });
        let (session, grandchild) =
            stand_in_session(&transcript, Duration::from_secs(120), switch.signal()).await;
        assert_eq!(session.outcome().end, End::Killed);
        let grandchild = grandchild.unwrap();
        assert!(has_exited(grandchild), "the grandchild survived the kill");
    }

    /// Git runs this script with the shell it brings along.
    fn script(script: &str) -> Command {
        let mut git = quiet::command("git");
        git.args(["-c", &format!("alias.stand-in=!{script}"), "stand-in"]);
        git
    }

    #[tokio::test]
    async fn a_command_that_goes_on_writing_has_all_the_time_it_needs() {
        // The shell itself may take a while to start on a busy PC.
        let script = script("for i in $(seq 13); do echo $i; sleep 2; done; echo end >&2");
        let written = output_of(script, Duration::from_secs(20), KillSignal::never());
        let Written::Exited(output) = written.await.unwrap() else {
            panic!("it was ended");
        };
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 13);
        assert_eq!(String::from_utf8_lossy(&output.stderr), "end\n");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn what_a_command_left_running_does_not_hold_up_its_end() {
        let written = output_of(
            script("sleep 600 & echo done"),
            Duration::from_secs(500),
            KillSignal::never(),
        );
        let written = tokio::time::timeout(Duration::from_secs(120), written).await;
        assert!(matches!(written, Ok(Ok(Written::Exited(_)))), "{written:?}");
    }

    #[tokio::test]
    async fn a_kill_before_the_start_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let switch = KillSwitch::default();
        switch.kill();
        let runner = ClaudeRunner {
            find: || Some(PathBuf::from("does-not-exist.exe")),
        };
        let outcome = runner
            .run(spec(dir.path().join("t.jsonl"), switch.signal()))
            .await
            .unwrap();
        assert_eq!(outcome.end, End::Killed);
        assert!(!dir.path().join("t.jsonl").exists());
    }

    /// A real, tiny session: `cargo test -- --ignored`. Spends a few tokens.
    #[tokio::test]
    #[ignore = "starts a real claude session"]
    async fn a_real_session_completes_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let runner = ClaudeRunner::default();
        let mut spec = RunSpec {
            cwd: dir.path().to_owned(),
            prompt: "Reply with the single word: ok".to_owned(),
            says: Vec::new(),
            inbox: Inbox::default(),
            plugin_dir,
            default_branch: "main".to_owned(),
            transcript: transcript::path(dir.path(), 3, "implement-1.jsonl"),
            timeout: Duration::from_secs(300),
            kill: KillSignal::never(),
            feed: Feed::default(),
            contract: None,
        };
        let first = runner.run(spec.clone()).await.unwrap();
        assert!(
            matches!(first.end, End::Completed { .. }),
            "{first:?}\n{}",
            std::fs::read_to_string(&spec.transcript).unwrap_or_default()
        );
        let session_id = first.session_id.unwrap();

        spec.prompt = "Reply with the single word: again".to_owned();
        spec.inbox = Inbox::default();
        spec.transcript = transcript::path(dir.path(), 3, "implement-2.jsonl");
        let second = runner.resume(&session_id, spec).await.unwrap();
        assert!(matches!(second.end, End::Completed { .. }), "{second:?}");
        assert_eq!(second.session_id.as_deref(), Some(session_id.as_str()));
    }
}
