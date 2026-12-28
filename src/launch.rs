//! The start of the app: the command line, the detached copy that gives a shell its prompt
//! back, and the entry that starts afterhours when the owner signs in to Windows.
//!
//! `main` calls [`begin`] before anything else. A shell such as Git Bash waits for the program
//! it started, and `afterhours . | cat` for everyone who holds its output. So the process a
//! shell started only starts a copy of itself, without a console and without a single handle of
//! the shell, and ends at once with 0. The copy opens the window, or hands its folder to the app
//! that runs already ([`handed`]). Debug builds stay in the shell with their log.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::runner::{CONTRACT_BRANCH, CONTRACT_ISSUE};

/// What `--help` prints.
pub const HELP: &str = "\
Runs Claude Code over the issues of GitHub milestones.

Usage: afterhours [folder]

  folder         Any folder in the project's checkout. Without one, the folder you are in
                 when it is in a checkout, else the projects of last time.
  -h, --help     Shows this text.
  -V, --version  Shows the version.";

const TWO_FOLDERS: &str =
    "Only one folder can be opened at a time. Put one with spaces in its name in quotes.";

/// Marks the copy: it was started for a shell and starts no copy of its own.
const FROM_SHELL: &str = "--from-shell";
/// Starts without showing the window, for [`autostart_command`].
const TRAY: &str = "--tray";

/// What the app opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    /// The folder the owner named, absolute. If it is no project, they want to know why.
    Folder(PathBuf),
    /// The folder the owner's shell stood in: open it when it is in a checkout, else do as for
    /// [`Open::Last`].
    Here(PathBuf),
    /// The projects of last time.
    Last,
    /// The same without showing the window: Windows started it.
    Tray,
}

/// A command line that was understood.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    Help,
    Version,
    Start(Args),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Args {
    folder: Option<PathBuf>,
    from_shell: bool,
    tray: bool,
}

impl Args {
    fn open(self, cwd: &Path) -> Open {
        match self.folder {
            _ if self.tray => Open::Tray,
            Some(folder) => {
                let folder = cwd.join(folder);
                Open::Folder(std::path::absolute(&folder).unwrap_or(folder))
            }
            None if self.from_shell => Open::Here(cwd.to_owned()),
            None => Open::Last,
        }
    }
}

/// Everything before the app itself: cleans the environment, answers `--help` and `--version`,
/// and gives a shell its prompt back. `Err` is the code to end with at once. Call it first in
/// `main`, before another thread runs.
pub fn begin() -> Result<Open, ExitCode> {
    forget_who_started_it();
    let mut args = match parse(env::args_os().skip(1)) {
        Ok(Line::Start(args)) => args,
        Ok(Line::Help) => {
            print(io::stdout(), HELP);
            return Err(ExitCode::SUCCESS);
        }
        Ok(Line::Version) => {
            print(
                io::stdout(),
                concat!("afterhours ", env!("CARGO_PKG_VERSION")),
            );
            return Err(ExitCode::SUCCESS);
        }
        Err(error) => {
            print(io::stderr(), &format!("{error}\n\n{HELP}"));
            return Err(ExitCode::from(2));
        }
    };
    let copy = args.from_shell;
    args.from_shell = copy || windows::started_by_a_shell();
    let detach = args.from_shell && !copy && !cfg!(debug_assertions);
    let open = args.open(&env::current_dir().unwrap_or_default());
    // If the copy does not start, the window opens all the same; only the shell waits for it.
    if detach && start_copy(&open).is_ok() {
        return Err(ExitCode::SUCCESS);
    }
    Ok(open)
}

/// Prints where the shell sends the output, else on the shell's console. PowerShell and `cmd` do
/// not wait for a program with a window, so there the prompt stands before it.
fn print(mut to: impl io::Write + AsRawHandle, text: &str) {
    let gap = if windows::take_the_shells_console(&to) {
        "\n"
    } else {
        ""
    };
    let _ = writeln!(to, "{gap}{text}");
}

/// What a second start wants from the app that runs: its arguments, the program's name first,
/// and its working directory.
pub fn handed(args: &[String], cwd: &Path) -> Open {
    match parse(args.iter().skip(1).map(OsString::from)) {
        Ok(Line::Start(args)) => args.open(cwd),
        _ => Open::Last,
    }
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Line, String> {
    let mut start = Args::default();
    for arg in args {
        let text = arg.to_string_lossy();
        match text.as_ref() {
            "-h" | "--help" | "/?" => return Ok(Line::Help),
            "-V" | "--version" => return Ok(Line::Version),
            TRAY => start.tray = true,
            FROM_SHELL => start.from_shell = true,
            option if option.starts_with('-') => return Err(format!("Unknown option {option}")),
            "" => {}
            _ if start.folder.is_some() => {
                return Err(TWO_FOLDERS.to_owned());
            }
            // PowerShell turns 'C:\my folder\' into an argument with a quote at its end.
            quoted if quoted.ends_with('"') => {
                start.folder = Some(quoted.trim_end_matches('"').into());
            }
            _ => start.folder = Some(arg.into()),
        }
    }
    Ok(Line::Start(start))
}

/// Starts this program again for the folder, on its own.
fn start_copy(open: &Open) -> io::Result<()> {
    windows::start_detached(&env::current_exe()?, &copy_args(open))
}

fn copy_args(open: &Open) -> Vec<&OsStr> {
    let mut args = vec![OsStr::new(FROM_SHELL)];
    match open {
        Open::Folder(folder) => args.push(folder.as_os_str()),
        Open::Tray => args.push(OsStr::new(TRAY)),
        // It gets the same working directory.
        Open::Here(_) | Open::Last => {}
    }
    args
}

/// Takes out of this process's environment what was meant for the one command that started it.
/// The app and all it starts keep the environment for days, for every project.
fn forget_who_started_it() {
    let names: Vec<OsString> = env::vars_os().map(|(name, _)| name).collect();
    let of_claude = claude_session_variables(names.iter().cloned());
    let of_git = names.into_iter().filter(|name| of_one_repository(name));
    for name in of_claude.into_iter().chain(of_git) {
        // SAFETY: `begin` runs before other threads, and on Windows this is always sound.
        unsafe { env::remove_var(name) };
    }
}

/// `git` tells its aliases and hooks with these which repository they are for. A `git` that has
/// them asks that one, whatever folder it is run in. The names are those of `git rev-parse
/// --local-env-vars` that `git` sets, and the dates it gives a hook.
fn of_one_repository(name: &OsStr) -> bool {
    const NAMES: [&str; 14] = [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_DATE",
        "GIT_COMMON_DIR",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_QUARANTINE_PATH",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
    ];
    NAMES.iter().any(|known| name.eq_ignore_ascii_case(known))
}

/// Takes what a Claude session tells its own commands, or every session afterhours starts would
/// believe it runs inside that one.
///
/// None of `names` unless a Claude session set them.
fn claude_session_variables(names: impl Iterator<Item = OsString>) -> Vec<OsString> {
    // Windows does not tell `Path` from `PATH`.
    let upper = |name: &OsStr| name.to_string_lossy().to_uppercase();
    let names: Vec<OsString> = names.collect();
    if !names.iter().any(|name| upper(name) == "CLAUDECODE") {
        return Vec::new();
    }
    let of_the_session = |name: &OsString| match upper(name).as_str() {
        // The owner sets this one.
        "CLAUDE_CONFIG_DIR" => false,
        "AI_AGENT"
        | "ANTHROPIC_BASE_URL"
        | "MCP_CONNECTION_NONBLOCKING"
        | "MCP_SERVER_CONNECTION_BATCH_SIZE"
        // Its own contract, when afterhours started it: no other session may be held to that.
        | CONTRACT_ISSUE
        | CONTRACT_BRANCH => true,
        name => name.starts_with("CLAUDE"),
    };
    names.into_iter().filter(of_the_session).collect()
}

/// Whether and how Windows starts afterhours when the owner signs in.
pub trait Autostart: Send + Sync + 'static {
    /// The command it starts, if there is one.
    fn read(&self) -> io::Result<Option<String>>;
    fn write(&self, command: &str) -> io::Result<()>;
    /// No error when there is none.
    fn remove(&self) -> io::Result<()>;
}

/// Keeps the entry there exactly while `on`, and writes only when something changes. An entry
/// of an afterhours that was at another place is corrected.
pub fn set_autostart(entry: &dyn Autostart, exe: &Path, on: bool) -> io::Result<()> {
    let wanted = on.then(|| autostart_command(exe));
    if entry.read().is_ok_and(|now| now == wanted) {
        return Ok(());
    }
    match wanted {
        Some(command) => entry.write(&command),
        None => entry.remove(),
    }
}

fn autostart_command(exe: &Path) -> String {
    format!("\"{}\" {TRAY}", exe.display())
}

/// The real [`Autostart`]: a value in the user's own `Run` key. Debug builds have their own, so
/// they never take away or replace the entry of the installed app.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunKey;

const RUN_VALUE: &str = if cfg!(debug_assertions) {
    "afterhours-dev"
} else {
    "afterhours"
};

impl Autostart for RunKey {
    fn read(&self) -> io::Result<Option<String>> {
        windows::read_run(windows::USER, RUN_VALUE)
    }

    fn write(&self, command: &str) -> io::Result<()> {
        windows::write_run(windows::USER, RUN_VALUE, command)
    }

    fn remove(&self) -> io::Result<()> {
        windows::remove_run(windows::USER, RUN_VALUE)
    }
}

/// No entry at all, for an app that was given a data folder of its own: Windows would start it
/// on the owner's.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoAutostart;

impl Autostart for NoAutostart {
    fn read(&self) -> io::Result<Option<String>> {
        Ok(None)
    }

    fn write(&self, _command: &str) -> io::Result<()> {
        Ok(())
    }

    fn remove(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Tells the owner in a dialog of Windows' own why the app does not start, for what goes wrong
/// before there is a window. Returns when they have read it.
pub fn say_why(error: &str) {
    windows::message("afterhours cannot start", error);
}

/// The calls into Windows.
mod windows {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE,
        INVALID_HANDLE_VALUE, WIN32_ERROR,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, FreeConsole};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
        RegSetKeyValueW,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };

    /// The part of the registry that belongs to the user.
    pub const USER: HKEY = HKEY_CURRENT_USER;
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    /// Whether a shell or another program with a console or pipes started this one. Explorer,
    /// the Start menu and the `Run` key give none of them.
    pub fn started_by_a_shell() -> bool {
        let handles = [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ];
        if handles.into_iter().any(leads_somewhere) {
            return true;
        }
        // PowerShell gives a program with a window no handles, but it has a console.
        // SAFETY: plain calls without pointers.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) != 0 && FreeConsole() != 0 }
    }

    /// A program with a window has no console, so what it prints is lost in a shell that gave it
    /// no handle for it. Then this takes the console of the shell and says so.
    pub fn take_the_shells_console(output: &impl AsRawHandle) -> bool {
        // SAFETY: a plain call without pointers.
        !leads_somewhere(output.as_raw_handle())
            && unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0
    }

    pub fn message(title: &str, text: &str) {
        let (title, text) = (wide(title), wide(text));
        let kind = MB_OK | MB_ICONERROR | MB_SETFOREGROUND;
        // SAFETY: both texts end with a zero and outlive the call.
        unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), kind) };
    }

    fn leads_somewhere(handle: HANDLE) -> bool {
        // SAFETY: a plain call; a handle that is none gives FILE_TYPE_UNKNOWN.
        !handle.is_null()
            && handle != INVALID_HANDLE_VALUE
            && unsafe { GetFileType(handle) } != FILE_TYPE_UNKNOWN
    }

    /// Starts a program that shares nothing with this one: no console, no handle, and not the
    /// job of the terminal when that lets it go. std's `Command` always passes on every handle
    /// that can be inherited, and with it the pipe that `| cat` waits for.
    pub fn start_detached(program: &Path, args: &[&OsStr]) -> io::Result<()> {
        let name = wide(program.as_os_str());
        let info = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            // Its standard handles are the three empty ones in here.
            dwFlags: STARTF_USESTDHANDLES,
            ..Default::default()
        };
        let start = |flags| {
            // Windows may write into it.
            let mut line = command_line(program, args);
            let mut started = PROCESS_INFORMATION::default();
            // SAFETY: both texts end with a zero, and everything outlives the call.
            let done = unsafe {
                CreateProcessW(
                    name.as_ptr(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    flags,
                    null(),
                    null(),
                    &info,
                    &mut started,
                )
            };
            if done == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(started)
        };
        let refused = |error: &io::Error| error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
        let started = match start(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB) {
            Err(error) if refused(&error) => start(DETACHED_PROCESS)?,
            started => started?,
        };
        // SAFETY: the handles are this process's own and not used again. The first call passes
        // on the right to come to the front that the shell gave this process.
        unsafe {
            AllowSetForegroundWindow(started.dwProcessId);
            CloseHandle(started.hThread);
            CloseHandle(started.hProcess);
        }
        Ok(())
    }

    /// Every argument in quotes, as `CommandLineToArgvW` and std read them.
    pub(super) fn command_line(program: &Path, args: &[&OsStr]) -> Vec<u16> {
        const QUOTE: u16 = b'"' as u16;
        const BACKSLASH: u16 = b'\\' as u16;
        let mut line = Vec::new();
        for arg in [program.as_os_str()].iter().chain(args) {
            if !line.is_empty() {
                line.push(b' ' as u16);
            }
            line.push(QUOTE);
            // Before a quote a backslash counts only when doubled.
            let mut backslashes = 0;
            for c in arg.encode_wide() {
                if c == QUOTE {
                    line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
                }
                backslashes = if c == BACKSLASH { backslashes + 1 } else { 0 };
                line.push(c);
            }
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
            line.push(QUOTE);
        }
        line.push(0);
        line
    }

    pub fn read_run(root: HKEY, name: &str) -> io::Result<Option<String>> {
        let (key, name) = (wide(RUN), wide(name));
        // A `Run` command is shorter: Windows starts none beyond 260 characters.
        let mut text = [0_u16; 1024];
        let mut bytes = size_of_val(&text) as u32;
        // SAFETY: the texts end with a zero, and `bytes` is the size of `text`.
        let result = unsafe {
            RegGetValueW(
                root,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                text.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(result)?;
        let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
        Ok(Some(String::from_utf16_lossy(&text[..end])))
    }

    pub fn write_run(root: HKEY, name: &str, command: &str) -> io::Result<()> {
        let (key, name, text) = (wide(RUN), wide(name), wide(command));
        let bytes = size_of_val(text.as_slice()) as u32;
        // SAFETY: the texts end with a zero, and `bytes` is the size of `text`.
        check(unsafe {
            RegSetKeyValueW(
                root,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                text.as_ptr().cast(),
                bytes,
            )
        })
    }

    pub fn remove_run(root: HKEY, name: &str) -> io::Result<()> {
        let (key, name) = (wide(RUN), wide(name));
        // SAFETY: the texts end with a zero.
        match unsafe { RegDeleteKeyValueW(root, key.as_ptr(), name.as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            result => check(result),
        }
    }

    fn check(result: WIN32_ERROR) -> io::Result<()> {
        match result {
            ERROR_SUCCESS => Ok(()),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    pub(super) fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
        text.as_ref().encode_wide().chain([0]).collect()
    }
}

/// An entry in memory, for tests of what stands on [`Autostart`].
#[cfg(test)]
pub mod fake {
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, Default)]
    pub struct FakeAutostart {
        entry: Mutex<Option<String>>,
        changes: Mutex<u32>,
    }

    impl FakeAutostart {
        pub fn entry(&self) -> Option<String> {
            self.entry.lock().unwrap().clone()
        }

        /// How often it was written or removed.
        pub fn changes(&self) -> u32 {
            *self.changes.lock().unwrap()
        }

        fn set(&self, entry: Option<String>) {
            *self.entry.lock().unwrap() = entry;
            *self.changes.lock().unwrap() += 1;
        }
    }

    impl Autostart for FakeAutostart {
        fn read(&self) -> io::Result<Option<String>> {
            Ok(self.entry())
        }

        fn write(&self, command: &str) -> io::Result<()> {
            self.set(Some(command.to_owned()));
            Ok(())
        }

        fn remove(&self) -> io::Result<()> {
            self.set(None);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeAutostart;
    use super::*;

    fn line(args: &[&str]) -> Result<Line, String> {
        parse(args.iter().map(OsString::from))
    }

    /// What a start with these arguments in `C:\\repos` opens.
    fn opens(args: &[&str]) -> Open {
        match line(args) {
            Ok(Line::Start(args)) => args.open(Path::new(r"C:\repos")),
            other => panic!("{args:?} gives {other:?}"),
        }
    }

    fn folder(path: &str) -> Open {
        Open::Folder(path.into())
    }

    #[test]
    fn a_folder_starts_at_the_working_directory() {
        assert_eq!(opens(&["engine"]), folder(r"C:\repos\engine"));
        assert_eq!(opens(&["."]), folder(r"C:\repos"));
        assert_eq!(opens(&[r"..\other place"]), folder(r"C:\other place"));
        assert_eq!(opens(&["D:/work/engine"]), folder(r"D:\work\engine"));
        assert_eq!(opens(&[r"\\wsl$\home\x"]), folder(r"\\wsl$\home\x"));
    }

    #[test]
    fn powershells_quote_at_the_end_of_a_folder_is_taken_away() {
        assert_eq!(opens(&["C:\\my folder\""]), folder(r"C:\my folder"));
    }

    #[test]
    fn without_a_folder_only_a_shells_working_directory_counts() {
        assert_eq!(opens(&[]), Open::Last);
        assert_eq!(opens(&[FROM_SHELL]), Open::Here(r"C:\repos".into()));
        assert_eq!(opens(&[TRAY]), Open::Tray);
    }

    #[test]
    fn help_and_version_win_over_a_folder() {
        for help in ["-h", "--help", "/?"] {
            assert_eq!(line(&[".", help]), Ok(Line::Help));
        }
        for version in ["-V", "--version"] {
            assert_eq!(line(&[version, "."]), Ok(Line::Version));
        }
    }

    #[test]
    fn what_makes_no_sense_is_refused() {
        assert_eq!(line(&["--serve"]), Err("Unknown option --serve".to_owned()));
        let two = line(&[r"C:\my", "folder"]).unwrap_err();
        assert!(two.contains("in quotes"), "{two}");
        for hidden in [TRAY, FROM_SHELL] {
            assert!(!HELP.contains(hidden));
        }
    }

    #[test]
    fn the_copy_opens_what_the_shell_asked_for() {
        let cwd = Path::new(r"C:\repos");
        for open in [
            folder(r"C:\other place\"),
            Open::Here(cwd.into()),
            Open::Tray,
        ] {
            let args = copy_args(&open).into_iter().map(OsStr::to_owned);
            let Ok(Line::Start(args)) = parse(args) else {
                panic!("{open:?}");
            };
            assert!(args.from_shell, "it would start copies for ever");
            assert_eq!(args.open(cwd), open);
        }
    }

    #[test]
    fn a_second_start_hands_over_what_it_was_started_with() {
        let cwd = Path::new(r"C:\repos");
        let hand = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            handed(&args, cwd)
        };
        let exe = r"C:\afterhours.exe";
        assert_eq!(hand(&[exe, "."]), folder(r"C:\repos"));
        assert_eq!(hand(&[exe, FROM_SHELL]), Open::Here(cwd.into()));
        assert_eq!(hand(&[exe, TRAY]), Open::Tray);
        assert_eq!(hand(&[exe]), Open::Last);
        assert_eq!(hand(&[exe, "--no-such"]), Open::Last);
        assert_eq!(hand(&[]), Open::Last);
    }

    #[test]
    fn only_what_a_claude_session_set_is_forgotten() {
        let forgotten = |names: &[&str]| {
            let names = names.iter().map(OsString::from);
            claude_session_variables(names)
        };
        let owners = [
            "PATH",
            "CLAUDE_CONFIG_DIR",
            "ANTHROPIC_API_KEY",
            "MCP_TIMEOUT",
            "AFTERHOURS_HOME",
        ];
        let sessions = [
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "claude_pid",
            "AI_AGENT",
            "ANTHROPIC_BASE_URL",
            "MCP_CONNECTION_NONBLOCKING",
            "MCP_SERVER_CONNECTION_BATCH_SIZE",
            "AFTERHOURS_ISSUE",
            "AFTERHOURS_BRANCH",
        ];
        assert_eq!(forgotten(&[&owners[..], &sessions[..]].concat()), sessions);
        // Without a session around it the owner set all of them.
        assert!(forgotten(&["CLAUDE_CODE_USE_BEDROCK", "ANTHROPIC_BASE_URL"]).is_empty());
    }

    #[test]
    fn the_repository_of_a_git_alias_is_forgotten() {
        for name in ["GIT_DIR", "git_work_tree", "GIT_INDEX_FILE", "GIT_PREFIX"] {
            assert!(of_one_repository(OsStr::new(name)), "{name}");
        }
        // The owner may have set these for all repositories.
        for name in ["GIT_SSH_COMMAND", "GIT_AUTHOR_NAME", "GIT_EDITOR", "PATH"] {
            assert!(!of_one_repository(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn arguments_are_quoted_for_windows() {
        let args = [OsStr::new(FROM_SHELL), OsStr::new(r"C:\my work\")];
        let line = windows::command_line(Path::new(r"C:\a b\x.exe"), &args);
        assert_eq!(
            String::from_utf16(&line).unwrap(),
            "\"C:\\a b\\x.exe\" \"--from-shell\" \"C:\\my work\\\\\"\0"
        );
    }

    /// No folder has one in its name, but the owner may type one, and what they typed must not
    /// fall apart into other arguments.
    #[test]
    fn a_quote_in_an_argument_stays_one() {
        let hard = [r#"C:\x\a" --tray "b"#, r#"C:\x\"#, r#"\\" "#, r#"a\\b\"c"#];
        let args: Vec<&OsStr> = hard.iter().map(OsStr::new).collect();
        let line = windows::command_line(Path::new(r"C:\a b\x.exe"), &args);
        assert_eq!(split(&line)[1..], hard);
    }

    /// What Windows makes of a command line.
    fn split(line: &[u16]) -> Vec<String> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
        let mut count = 0;
        // SAFETY: the line ends with a zero; the answer is `count` texts that do, too.
        unsafe {
            let args = CommandLineToArgvW(line.as_ptr(), &mut count);
            let read = |at| {
                let start: *const u16 = *args.add(at);
                let length = (0..).take_while(|at| *start.add(*at) != 0).count();
                String::from_utf16(std::slice::from_raw_parts(start, length)).unwrap()
            };
            let all = (0..count as usize).map(read).collect();
            LocalFree(args.cast());
            all
        }
    }

    #[test]
    fn autostart_is_written_only_when_it_changes() {
        let entry = FakeAutostart::default();
        let exe = Path::new(r"C:\Program Files\afterhours.exe");
        set_autostart(&entry, exe, false).unwrap();
        assert_eq!(entry.changes(), 0);
        for _ in 0..2 {
            set_autostart(&entry, exe, true).unwrap();
        }
        let command = "\"C:\\Program Files\\afterhours.exe\" --tray";
        assert_eq!(entry.entry().as_deref(), Some(command));
        assert_eq!(entry.changes(), 1);
        set_autostart(&entry, Path::new(r"D:\afterhours.exe"), true).unwrap();
        let moved = "\"D:\\afterhours.exe\" --tray";
        assert_eq!(entry.entry().as_deref(), Some(moved));
        for _ in 0..2 {
            set_autostart(&entry, exe, false).unwrap();
        }
        assert_eq!((entry.entry(), entry.changes()), (None, 3));
    }

    /// Uses a registry file of the test's own, which only this process sees.
    #[test]
    fn a_run_entry_is_written_read_and_removed() {
        use windows_sys::Win32::System::Registry::{
            HKEY, KEY_ALL_ACCESS, RegCloseKey, RegLoadAppKeyW,
        };
        let dir = tempfile::tempdir().unwrap();
        let file = windows::wide(dir.path().join("test.hive"));
        let mut root: HKEY = std::ptr::null_mut();
        // SAFETY: the path ends with a zero and `root` outlives the call.
        let loaded = unsafe { RegLoadAppKeyW(file.as_ptr(), &mut root, KEY_ALL_ACCESS, 0, 0) };
        assert_eq!(loaded, 0);
        let read = || windows::read_run(root, "test").unwrap();
        assert_eq!(read(), None);
        windows::remove_run(root, "test").unwrap();
        for command in ["\"C:\\Bücher & x\\afterhours.exe\" --tray", "short"] {
            windows::write_run(root, "test", command).unwrap();
            assert_eq!(read().as_deref(), Some(command));
        }
        assert_eq!(windows::read_run(root, "other").unwrap(), None);
        windows::remove_run(root, "test").unwrap();
        assert_eq!(read(), None);
        // SAFETY: the key was opened above and is not used again.
        unsafe { RegCloseKey(root) };
    }

    const ROLE: &str = "AFTERHOURS_TEST_LAUNCH_ROLE";
    const PLACE: &str = "AFTERHOURS_TEST_LAUNCH_PLACE";
    const STAND_IN: [&str; 3] = ["launch::tests::stand_in", "--exact", "--nocapture"];
    /// An argument that a wrong quote would split or join.
    const HARD: &str = r"C:\a b\";

    /// Waits up to 20 s for a file; returns whether it came.
    fn comes(file: &Path) -> bool {
        (0..400).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            file.exists()
        })
    }

    /// Not a test by itself: [`a_detached_copy_holds_nothing_of_the_shell`] starts this test
    /// program as the process a shell starts, and that one starts it as the copy.
    #[test]
    fn stand_in() {
        let Some(role) = env::var_os(ROLE) else {
            return;
        };
        let place = PathBuf::from(env::var_os(PLACE).unwrap());
        if role == "shell" {
            // SAFETY: always sound on Windows.
            unsafe { env::set_var(ROLE, "copy") };
            let mut args: Vec<&OsStr> = STAND_IN.iter().map(OsStr::new).collect();
            args.push(OsStr::new(HARD));
            windows::start_detached(&env::current_exe().unwrap(), &args).unwrap();
            return;
        }
        let quoted = env::args_os().next_back().is_some_and(|last| last == HARD);
        let shell = windows::started_by_a_shell();
        let told = format!("quoted: {quoted}, holds something of a shell: {shell}");
        std::fs::write(place.join("new"), told).unwrap();
        std::fs::rename(place.join("new"), place.join("up")).unwrap();
        comes(&place.join("go"));
        std::fs::write(place.join("ended"), "").unwrap();
    }

    #[test]
    fn a_detached_copy_holds_nothing_of_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path();
        #[allow(clippy::disallowed_methods)]
        let shell = std::process::Command::new(env::current_exe().unwrap())
            .args(STAND_IN)
            .env(ROLE, "shell")
            .env(PLACE, place)
            // Reads to the end of its output, as `| cat` does.
            .output()
            .unwrap();
        assert!(shell.status.success(), "{shell:?}");
        assert!(!place.join("ended").exists(), "it waited for the copy");
        assert!(comes(&place.join("up")), "the copy did not start");
        let told = std::fs::read_to_string(place.join("up")).unwrap();
        assert_eq!(told, "quoted: true, holds something of a shell: false");
        std::fs::write(place.join("go"), "").unwrap();
        assert!(comes(&place.join("ended")));
    }
}
