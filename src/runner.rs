//! Runs one `claude -p --output-format stream-json` session per step in the issue's worktree:
//! writes the transcript, records the session id, enforces the hard timeout with a Windows
//! Job Object (closing it kills the whole process tree) and resumes with `--resume`.
//!
//! The pipeline depends on the [`Runner`] trait only. [`ClaudeRunner`] is the real one;
//! tests use [`fake::FakeRunner`] and never start `claude`. What an [`Outcome`] means on
//! GitHub, and waiting for a usage limit to reset, is the per-issue steps' job.
//! Design doc: "Each issue", "Safety and failures", "Stack and structure" (Agent sessions and
//! Hard timeouts rows).

use std::{
    env,
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, watch},
};

use crate::transcript;

/// How long the runner keeps reading a session's output after its process tree ended.
const DRAIN: Duration = Duration::from_secs(10);
/// How much of `claude`'s stderr a failed outcome keeps.
const STDERR_TAIL: usize = 4000;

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
    /// Where the stream goes, line by line; see [`transcript_path`]. Appended to.
    pub transcript: PathBuf,
    /// The hard timeout: when it passes, the whole process tree is ended.
    pub timeout: Duration,
    /// Ends the session early when the owner asks.
    pub kill: KillSignal,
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
    /// Exit code 0 and a successful result; `result` is the session's final message.
    Completed { result: String },
    /// A non-zero exit, an error result or no result at all (a blocked permission in auto
    /// mode ends here too).
    Failed {
        exit_code: Option<i32>,
        error: String,
    },
    /// The hard timeout passed.
    TimedOut,
    /// The usage limit was hit; `resets_at` is a Unix time in seconds, when `claude` said.
    UsageLimit { resets_at: Option<u64> },
    /// A kill request ended it.
    Killed,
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

    /// Opens session `session_id` in a terminal window on this PC, for the owner to talk to
    /// it there. Returns once the window is closed.
    fn open_terminal(
        &self,
        session_id: &str,
        cwd: &Path,
        plugin_dir: &Path,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// `<data_dir>/transcripts/<issue>/<step>-<attempt>.jsonl`.
pub fn transcript_path(data_dir: &Path, issue: u64, step: &str, attempt: u32) -> PathBuf {
    data_dir
        .join("transcripts")
        .join(issue.to_string())
        .join(format!("{step}-{attempt}.jsonl"))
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
/// --verbose --permission-mode auto --plugin-dir <dir>` in the worktree, one Job Object per
/// session. Its stdin stays open until the turn's result, for the owner's messages.
#[derive(Debug, Clone)]
pub struct ClaudeRunner {
    program: PathBuf,
}

impl ClaudeRunner {
    /// Uses the configured executable, else the first `claude.exe` or `claude.cmd` on `PATH`.
    /// A `.cmd` shim is fine: Rust runs it through `cmd.exe`, and the job holds its children.
    pub fn new(configured: Option<&Path>) -> anyhow::Result<Self> {
        let program = match configured {
            Some(path) if path.is_file() => path.to_owned(),
            Some(path) => bail!("the configured claude {} does not exist", path.display()),
            None => find_on_path(env::var_os("PATH")).context(
                "cannot find claude on PATH: install Claude Code or set `claude` in the config",
            )?,
        };
        Ok(Self { program })
    }

    async fn session(&self, resume: Option<&str>, spec: RunSpec) -> anyhow::Result<Outcome> {
        // A new one's worktree was just made; an old one's may be gone since.
        if resume.is_some() {
            there(&spec.cwd)?;
        }
        let mut command = Command::new(&self.program);
        command
            .args(claude_args(&spec, resume))
            .current_dir(&spec.cwd);
        let session = run_process(
            command,
            Some(Input {
                prompt: spec.prompt,
                says: spec.says,
                inbox: spec.inbox,
            }),
            &spec.transcript,
            spec.timeout,
            spec.kill,
        )
        .await
        .with_context(|| format!("cannot run {}", self.program.display()))?;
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

    async fn open_terminal(
        &self,
        session_id: &str,
        cwd: &Path,
        plugin_dir: &Path,
    ) -> anyhow::Result<()> {
        there(cwd)?;
        let mut command = terminal(&self.program, session_id, cwd, plugin_dir)?;
        let status = command.status().await.context("cannot open a terminal")?;
        if !status.success() {
            tracing::info!(session_id, ?status, "the session's terminal is closed");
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
/// the window its own console, whatever the daemon's input and output are.
#[cfg(windows)]
fn terminal(
    program: &Path,
    session_id: &str,
    cwd: &Path,
    plugin_dir: &Path,
) -> anyhow::Result<Command> {
    let line = terminal_line(program, session_id, cwd, plugin_dir)?;
    let mut command = Command::new("cmd");
    command
        .raw_arg(line)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    Ok(command)
}

#[cfg(not(windows))]
fn terminal(_: &Path, _: &str, _: &Path, _: &Path) -> anyhow::Result<Command> {
    bail!("a session opens in a terminal on Windows only")
}

/// `cmd`'s arguments for [`terminal`]. In quotes, `cmd` takes only `"` and `%` as its own.
#[cfg_attr(not(windows), allow(dead_code))]
fn terminal_line(
    program: &Path,
    session_id: &str,
    cwd: &Path,
    plugin_dir: &Path,
) -> anyhow::Result<String> {
    let quoted = |text: &str| {
        if text.contains(['"', '%', '\r', '\n']) {
            bail!("cannot open a terminal with {text:?}");
        }
        Ok(format!("\"{}\"", text.trim_end_matches('\\')))
    };
    let path = |path: &Path| quoted(&path.to_string_lossy().replace('/', "\\"));
    let claude = format!(
        "{} --resume {} --permission-mode auto --plugin-dir {}",
        path(program)?,
        quoted(session_id)?,
        path(plugin_dir)?,
    );
    // `start` gives a batch file to a `cmd /k` that takes the wrong quotes away and stays open.
    let batch = program
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    let claude = if batch {
        format!("cmd /d /s /c \"{claude}\"")
    } else {
        claude
    };
    let cwd = path(cwd)?;
    Ok(format!(
        "/d /s /c \"start \"afterhours\" /wait /d {cwd} {claude}\""
    ))
}

fn claude_args(spec: &RunSpec, resume: Option<&str>) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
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
    args
}

fn find_on_path(path: Option<OsString>) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["claude.exe", "claude.cmd"]
    } else {
        &["claude"]
    };
    env::split_paths(&path?)
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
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

/// What a session gets on its stdin.
struct Input {
    prompt: String,
    says: Vec<String>,
    inbox: Inbox,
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
    if let (Some(input), Some(pipe)) = (input, child.stdin.take()) {
        tokio::spawn(write_messages(pipe, input, transcript.to_owned()));
    }
    let stream = Arc::new(Mutex::new(StreamParser::default()));
    let stdout = child.stdout.take().context("no stdout pipe")?;
    let reader = tokio::spawn(read_stream(stdout, file, stream.clone(), inbox.clone()));
    let stderr = Arc::new(Mutex::new(String::new()));
    let stderr_pipe = child.stderr.take().context("no stderr pipe")?;
    let stderr_reader = tokio::spawn(read_tail(stderr_pipe, stderr.clone()));

    let end = tokio::select! {
        status = child.wait() => ProcessEnd::Exited(status?.code()),
        () = tokio::time::sleep(timeout) => ProcessEnd::TimedOut,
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
) {
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut writing = true;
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
        stream.line(&String::from_utf8_lossy(&line));
        // The turn is over. What got in before this is still answered.
        if let Some(inbox) = &inbox
            && stream.result.is_some()
        {
            inbox.close();
        }
    }
    let _ = file.flush().await;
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
    /// Set when the usage limit was hit.
    pub usage_limit: Option<UsageLimit>,
    /// The text of the last API error message, such as "You've hit your session limit".
    pub api_error: Option<String>,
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
    /// Reads one line. Lines that are not JSON objects are skipped.
    pub fn line(&mut self, line: &str) {
        let Ok(event @ Value::Object(_)) = serde_json::from_str::<Value>(line.trim()) else {
            return;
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

        if (event.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true)
            || event.get("error").is_some_and(Value::is_string))
            && let Some(text) = message_text(&event)
        {
            self.api_error = Some(text);
        }

        if event.get("type").and_then(Value::as_str) == Some("result") {
            self.result = Some(ResultLine {
                subtype: string(&event, "subtype").unwrap_or_default(),
                is_error: event.get("is_error").and_then(Value::as_bool) == Some(true),
                result: string(&event, "result"),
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
        }
    }

    /// The best description of why the session failed.
    fn error(&self) -> Option<String> {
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
        self.api_error.clone()
    }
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

/// The outcome rule: a timeout or kill wins; then a clean success; then the usage limit;
/// anything else failed.
fn classify(end: ProcessEnd, stream: &StreamParser, stderr: &str) -> End {
    let exit_code = match end {
        ProcessEnd::TimedOut => return End::TimedOut,
        ProcessEnd::Killed => return End::Killed,
        ProcessEnd::Exited(code) => code,
    };
    if let Some(result) = &stream.result
        && exit_code == Some(0)
        && !result.is_error
        && result.subtype == "success"
    {
        return End::Completed {
            result: result.result.clone().unwrap_or_default(),
        };
    }
    if let Some(limit) = stream.usage_limit {
        return End::UsageLimit {
            resets_at: limit.resets_at,
        };
    }
    let error = stream
        .error()
        .or_else(|| {
            let stderr = stderr.trim();
            (!stderr.is_empty()).then(|| stderr.to_owned())
        })
        .unwrap_or_else(|| match &stream.result {
            Some(result) => format!("the session ended with result {:?}", result.subtype),
            None => "the session ended without a result".to_owned(),
        });
    End::Failed { exit_code, error }
}

/// One Windows Job Object per session, with kill-on-close: closing it, or the daemon dying,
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
    }

    /// What the session does to the world (GitHub, mostly) before it ends.
    pub type Effect = Box<dyn FnOnce() + Send>;

    /// One scripted answer.
    pub enum Script {
        /// End with this outcome.
        Outcome(Outcome),
        /// Run the effect, then end with the outcome.
        Then(Outcome, Effect),
        /// Run until the kill signal fires, then end as killed with this session id.
        UntilKilled { session_id: String },
        /// Run until the owner writes to it, then end with the outcome.
        UntilTold(Outcome),
    }

    /// Answers each call with the next scripted answer, and records the calls.
    #[derive(Default)]
    pub struct FakeRunner {
        scripts: Mutex<VecDeque<Script>>,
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
            self.calls.lock().unwrap().push(Call {
                resume: resume.map(str::to_owned),
                cwd: spec.cwd,
                prompt: spec.prompt,
                says: spec.says,
                transcript: spec.transcript,
            });
            let script = self.scripts.lock().unwrap().pop_front();
            match script {
                None => Err(anyhow!("the fake runner has no scripted outcome left")),
                Some(Script::Outcome(outcome)) => Ok(outcome),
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

        async fn open_terminal(&self, id: &str, cwd: &Path, _: &Path) -> anyhow::Result<()> {
            let opened = (id.to_owned(), cwd.to_owned());
            self.terminals.lock().unwrap().push(opened);
            self.window.notified().await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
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
                result: "ok".to_owned()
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
        assert_eq!(
            classify(ProcessEnd::Exited(Some(1)), &stream, "noise on stderr"),
            End::Failed {
                exit_code: Some(1),
                error: "No conversation found with session ID: \
                        00000000-0000-0000-0000-000000000000"
                    .to_owned()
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
            stream.api_error.as_deref(),
            Some("You've hit your session limit · resets 3:30pm (Europe/Berlin)")
        );
        assert_eq!(
            classify(ProcessEnd::Exited(Some(1)), &stream, ""),
            End::UsageLimit {
                resets_at: Some(1792589400)
            }
        );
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
                error: "the session ended without a result".to_owned()
            }
        );
        assert_eq!(
            classify(ProcessEnd::Exited(Some(3)), &parse(SUCCESS), ""),
            End::Failed {
                exit_code: Some(3),
                error: "the session ended with result \"success\"".to_owned()
            }
        );
        assert_eq!(
            classify(ProcessEnd::Exited(None), &StreamParser::default(), "boom\n"),
            End::Failed {
                exit_code: None,
                error: "boom".to_owned()
            }
        );
    }

    #[test]
    fn timeout_and_kill_win_over_the_stream() {
        let stream = parse(SUCCESS);
        assert_eq!(classify(ProcessEnd::TimedOut, &stream, ""), End::TimedOut);
        assert_eq!(classify(ProcessEnd::Killed, &stream, ""), End::Killed);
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
            transcript,
            timeout: Duration::from_secs(5),
            kill,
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
                .join(" ")
        };
        assert_eq!(
            args(None),
            "-p --input-format stream-json --output-format stream-json --verbose --permission-mode auto \
             --plugin-dir C:/after hours/plugin"
        );
        assert!(args(Some("abc")).ends_with("--plugin-dir C:/after hours/plugin --resume abc"));
    }

    #[test]
    fn transcripts_are_per_issue_step_and_attempt() {
        assert_eq!(
            transcript_path(Path::new("D:/data"), 3, "implement", 2),
            Path::new("D:/data/transcripts/3/implement-2.jsonl")
        );
    }

    #[test]
    fn claude_is_found_on_path_exe_first() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let names = if cfg!(windows) {
            ["claude.cmd", "claude.exe"]
        } else {
            ["claude", "claude"]
        };
        std::fs::write(second.path().join(names[0]), "").unwrap();
        let path = env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(
            find_on_path(Some(path.clone())),
            Some(second.path().join(names[0]))
        );
        std::fs::write(second.path().join(names[1]), "").unwrap();
        assert_eq!(find_on_path(Some(path)), Some(second.path().join(names[1])));
        assert_eq!(find_on_path(Some(first.path().into())), None);
        assert_eq!(find_on_path(None), None);
    }

    #[test]
    fn a_missing_configured_claude_is_an_error() {
        assert!(ClaudeRunner::new(Some(Path::new("does-not-exist/claude.exe"))).is_err());
    }

    #[tokio::test]
    async fn the_fake_answers_in_order_and_records_calls() {
        let done = Outcome {
            session_id: Some("s1".to_owned()),
            end: End::Completed {
                result: "done".to_owned(),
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
            Ok("grandchild") => std::thread::sleep(Duration::from_secs(120)),
            _ => {}
        }
    }

    fn stand_in_command(role: &str) -> std::process::Command {
        let mut command = std::process::Command::new(env::current_exe().unwrap());
        command
            .args(["runner::tests::stand_in", "--exact", "--nocapture"])
            .env(STAND_IN, role);
        command
    }

    /// Runs the stand-in until `end` and returns the session and the grandchild's pid.
    async fn stand_in_session(dir: &Path, timeout: Duration, kill: KillSignal) -> (Session, u32) {
        let transcript = dir.join("transcripts").join("3").join("implement-1.jsonl");
        let command = Command::from(stand_in_command("child"));
        let session = run_process(command, None, &transcript, timeout, kill)
            .await
            .unwrap();
        let text = std::fs::read_to_string(&transcript).unwrap();
        let line = text
            .lines()
            .find(|line| line.contains("grandchild"))
            .unwrap();
        let pid = serde_json::from_str::<Value>(line).unwrap()["grandchild"]
            .as_u64()
            .unwrap();
        (session, pid as u32)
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
                result: "the prompt|The owner: use \"tabs\"\nplease".to_owned()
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

    #[test]
    fn a_terminal_opens_the_session_in_its_worktree() {
        let line = |program: &str, cwd: &str| {
            terminal_line(
                Path::new(program),
                "abc-1",
                Path::new(cwd),
                Path::new("C:/data/plugin"),
            )
        };
        assert_eq!(
            line("C:/Program Files/claude.exe", "C:/my work/feat-x & y").unwrap(),
            "/d /s /c \"start \"afterhours\" /wait /d \"C:\\my work\\feat-x & y\" \
             \"C:\\Program Files\\claude.exe\" --resume \"abc-1\" --permission-mode auto \
             --plugin-dir \"C:\\data\\plugin\"\""
        );
        assert_eq!(
            line("C:/npm/claude.cmd", "C:/w").unwrap(),
            "/d /s /c \"start \"afterhours\" /wait /d \"C:\\w\" cmd /d /s /c \"\"C:\\npm\\claude.cmd\" \
             --resume \"abc-1\" --permission-mode auto --plugin-dir \"C:\\data\\plugin\"\"\""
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
        let started = std::time::Instant::now();
        let (session, grandchild) =
            stand_in_session(dir.path(), Duration::from_secs(3), KillSignal::never()).await;
        assert!(started.elapsed() < Duration::from_secs(60));
        let outcome = session.outcome();
        assert_eq!(outcome.end, End::TimedOut);
        assert_eq!(outcome.session_id.as_deref(), Some("stand-in"));
        assert!(
            has_exited(grandchild),
            "the grandchild survived the timeout"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_kill_request_ends_the_child_and_its_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let switch = KillSwitch::default();
        let killer = switch.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            killer.kill();
        });
        let (session, grandchild) =
            stand_in_session(dir.path(), Duration::from_secs(600), switch.signal()).await;
        assert_eq!(session.outcome().end, End::Killed);
        assert!(has_exited(grandchild), "the grandchild survived the kill");
    }

    #[tokio::test]
    async fn a_kill_before_the_start_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let switch = KillSwitch::default();
        switch.kill();
        let runner = ClaudeRunner {
            program: PathBuf::from("does-not-exist.exe"),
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
        let runner = ClaudeRunner::new(None).unwrap();
        let mut spec = RunSpec {
            cwd: dir.path().to_owned(),
            prompt: "Reply with the single word: ok".to_owned(),
            says: Vec::new(),
            inbox: Inbox::default(),
            plugin_dir,
            transcript: transcript_path(dir.path(), 3, "implement", 1),
            timeout: Duration::from_secs(300),
            kill: KillSignal::never(),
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
        spec.transcript = transcript_path(dir.path(), 3, "implement", 2);
        let second = runner.resume(&session_id, spec).await.unwrap();
        assert!(matches!(second.end, End::Completed { .. }), "{second:?}");
        assert_eq!(second.session_id.as_deref(), Some(session_id.as_str()));
    }
}
