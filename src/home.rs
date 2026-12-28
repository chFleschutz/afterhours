//! Where afterhours keeps its things: one folder in the user's profile with the list of open
//! projects (`app.json`), a lock against a second app on the same data, the log, and a folder
//! per repository with its run log and transcripts.
//!
//! ```text
//! .afterhours/
//!   app.lock  app.json  afterhours.log  plugin/<version>/  webview/
//!   projects/<owner>__<name>/  afterhours.db  transcripts/
//! ```

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, Write as _};
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::machine::DEFAULT_AT_ONCE;
use crate::model::{Activity, Fix, Problem, ProblemKind, ProjectSettings};
use crate::worktree;

/// Names another data root, for tests and for trying things out beside the real one.
pub const ROOT_VARIABLE: &str = "AFTERHOURS_HOME";

/// With less than this free on the drive of a project's worktrees, no new issue starts there:
/// each gets a checkout with a build of its own.
pub const MIN_FREE: u64 = 5 << 30;

/// The data root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    /// `AFTERHOURS_HOME`, else `.afterhours` in the user's profile. Debug builds use
    /// `.afterhours-dev`, so working on afterhours never touches the owner's own data.
    pub fn find() -> anyhow::Result<Self> {
        let named = std::env::var_os(ROOT_VARIABLE);
        let profile = std::env::var_os("USERPROFILE");
        let root = root(named, profile, cfg!(debug_assertions))
            .context("USERPROFILE is not set: cannot tell where to keep afterhours' data")?;
        Ok(Self::at(std::path::absolute(root)?))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Tells the app on this data root from others that may run beside it, so a second launch
    /// of one never ends up in another: `None` for the owner's own.
    pub fn instance(&self) -> Option<String> {
        instance(&self.root, std::env::var_os("USERPROFILE"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn log_file(&self) -> PathBuf {
        self.root.join("afterhours.log")
    }

    /// Where the window keeps its own data, such as unsent words.
    pub fn webview(&self) -> PathBuf {
        self.root.join("webview")
    }

    /// The folder of a repository (`owner/name`) with its run log and transcripts. It is not
    /// made here.
    pub fn project(&self, repo: &str) -> PathBuf {
        let folder = repo.to_lowercase().replace('/', "__");
        self.root.join("projects").join(folder)
    }

    /// Takes the data root for this process until the lock is dropped or the process ends,
    /// however it ends. `None` when another afterhours has it.
    pub fn lock(&self) -> anyhow::Result<Option<Lock>> {
        let path = self.root.join("app.lock");
        let cannot = || format!("cannot lock {}", path.display());
        fs::create_dir_all(&self.root).with_context(cannot)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(cannot)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error).with_context(cannot),
        }
    }

    /// The same, but waits for another afterhours to give it back.
    pub fn lock_within(&self, patience: Duration) -> anyhow::Result<Option<Lock>> {
        let until = Instant::now() + patience;
        loop {
            let lock = self.lock()?;
            if lock.is_some() || Instant::now() >= until {
                return Ok(lock);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Reads `app.json`. One that makes no sense is kept aside as `app.json.bad`, so nothing in
    /// it is lost when the next [`Home::save`] writes a new one. An error means that the file
    /// is there but can neither be read nor moved: then nothing may be saved over it.
    pub fn load(&self) -> anyhow::Result<AppFile> {
        let path = self.app_file();
        let unreadable = match patiently(|| fs::read(&path)) {
            Ok(bytes) => {
                // Notepad may put a mark in front.
                let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
                match serde_json::from_slice(text) {
                    Ok(app) => return Ok(app),
                    Err(error) => anyhow::Error::from(error),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(AppFile::default()),
            Err(error) => error.into(),
        };
        let aside = path.with_extension("json.bad");
        tracing::error!(
            "cannot read {}, starting without it; it is kept as {}: {unreadable:#}",
            path.display(),
            aside.display()
        );
        fs::rename(&path, &aside).with_context(|| {
            format!(
                "cannot read {} or move it away: {unreadable:#}",
                path.display()
            )
        })?;
        Ok(AppFile::default())
    }

    /// Writes `app.json` through a file beside it, so a crash or a power cut leaves the old one
    /// or the new one, never half of it. One call at a time.
    pub fn save(&self, app: &AppFile) -> anyhow::Result<()> {
        let path = self.app_file();
        let new = path.with_extension("json.new");
        let write = || -> io::Result<()> {
            fs::create_dir_all(&self.root)?;
            let mut file = File::create(&new)?;
            file.write_all(&serde_json::to_vec_pretty(app)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&new, &path)
        };
        patiently(write).with_context(|| format!("cannot write {}", path.display()))
    }

    fn app_file(&self) -> PathBuf {
        self.root.join("app.json")
    }
}

/// Does something with a file that another program may hold for a moment, as virus scanners and
/// backups do: it is tried again for a second.
fn patiently<T>(does: impl Fn() -> io::Result<T>) -> io::Result<T> {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
    let held = [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION].map(|code| Some(code as i32));
    for _ in 0..20 {
        match does() {
            Err(error) if held.contains(&error.raw_os_error()) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            done => return done,
        }
    }
    does()
}

const FOLDER: &str = ".afterhours";
/// Where debug builds keep their data.
const DEV_FOLDER: &str = ".afterhours-dev";

fn root(named: Option<OsString>, profile: Option<OsString>, debug: bool) -> Option<PathBuf> {
    let set = |value: Option<OsString>| value.filter(|value| !value.is_empty()).map(PathBuf::from);
    let folder = if debug { DEV_FOLDER } else { FOLDER };
    set(named).or_else(|| set(profile).map(|profile| profile.join(folder)))
}

fn instance(root: &Path, profile: Option<OsString>) -> Option<String> {
    // Rebuilt from its parts: a separator at the end makes no other folder.
    let place = |path: &Path| {
        let path: PathBuf = path.components().collect();
        path.to_string_lossy().to_lowercase()
    };
    let is = |folder: &str| {
        let profile = profile.as_ref().map(Path::new);
        profile.is_some_and(|profile| place(&profile.join(folder)) == place(root))
    };
    if is(FOLDER) {
        return None;
    }
    if is(DEV_FOLDER) {
        return Some("dev".to_owned());
    }
    // FNV-1a: two builds give the same folder the same name, which std's hash does not promise.
    let hash = place(root)
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    Some(format!("at-{hash:016x}"))
}

/// Holds the data root, see [`Home::lock`]. Child processes do not inherit it.
#[derive(Debug)]
#[must_use = "the data root is free again once this is dropped"]
pub struct Lock(#[expect(dead_code, reason = "Windows frees the lock with the handle")] File);

/// What the app remembers between two starts. Fields it does not know are left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppFile {
    /// In the order the owner opened them.
    pub projects: Vec<SavedProject>,
    /// How many Claude sessions run at once.
    pub at_once: u32,
    pub notifications: bool,
    /// When the owner last had the window in front of them, in Unix seconds.
    pub left_at: Option<u64>,
    /// The owner was told once that work goes on in the tray.
    pub hint_shown: bool,
    /// The settings of projects the owner closed, by project id, for when they open them again.
    pub closed: BTreeMap<String, ProjectSettings>,
}

impl Default for AppFile {
    fn default() -> Self {
        Self {
            projects: Vec::new(),
            at_once: DEFAULT_AT_ONCE,
            notifications: true,
            left_at: None,
            hint_shown: false,
            closed: BTreeMap::new(),
        }
    }
}

/// An open project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedProject {
    /// The main checkout.
    pub folder: PathBuf,
    /// `owner/name`, so the project keeps its run log when the folder is gone or moved.
    pub repo: Option<String>,
    pub settings: ProjectSettings,
    /// What its driver did last. Until it runs again, this says whether there is work to go on
    /// with: the app must not forget to come back for it, e.g. while the PC is offline.
    pub activity: Activity,
    /// "Pause all" paused it, so "Resume all" lets it go on.
    pub paused_together: bool,
}

/// The problem of a project whose worktrees lie on a drive that is nearly full. `None` also
/// when Windows does not say how full it is: that alone holds no work.
pub fn disk_problem(checkout: &Path) -> Option<Problem> {
    let worktree = worktree::worktree_path(checkout, "x");
    // The folder of the worktrees is there only after the first one.
    let folder = worktree
        .ancestors()
        .skip(1)
        .find(|folder| folder.is_dir())?;
    match free_space(folder) {
        Ok(free) => too_full(free, folder),
        Err(error) => {
            tracing::warn!(
                "cannot see how much of {} is free: {error}",
                folder.display()
            );
            None
        }
    }
}

fn too_full(free: u64, folder: &Path) -> Option<Problem> {
    if free >= MIN_FREE {
        return None;
    }
    let drive = folder.components().next()?.as_os_str().to_string_lossy();
    let tenths = (free * 10) >> 30;
    Some(Problem {
        kind: ProblemKind::DiskFull,
        text: format!(
            "Only {}.{} GB are free on {drive}, new issues need {} GB.",
            tenths / 10,
            tenths % 10,
            MIN_FREE >> 30
        ),
        fix: Some(Fix::Retry),
    })
}

/// The bytes this user can still write to the drive of an existing folder.
fn free_space(folder: &Path) -> io::Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let folder: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    let none = std::ptr::null_mut();
    // SAFETY: the path ends with a zero and `free` outlives the call.
    if unsafe { GetDiskFreeSpaceExW(folder.as_ptr(), &mut free, none, none) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, Home) {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("root"));
        (dir, home)
    }

    fn two_projects() -> AppFile {
        AppFile {
            projects: vec![
                SavedProject {
                    folder: r"C:\Work Space\Bücher".into(),
                    repo: Some("Me/Engine".to_owned()),
                    settings: ProjectSettings {
                        prepare: Some("scripts/setup.sh".to_owned()),
                        implement: None,
                        gate: Some("scripts/gate.sh".to_owned()),
                        checks: vec!["tools/check-*".to_owned()],
                        tests: vec!["tests/**".to_owned()],
                    },
                    activity: Activity::Paused,
                    paused_together: true,
                },
                SavedProject {
                    folder: r"D:\plain".into(),
                    ..SavedProject::default()
                },
            ],
            at_once: 3,
            notifications: false,
            left_at: Some(1_790_000_000),
            hint_shown: true,
            closed: BTreeMap::from([(
                "me/old".to_owned(),
                ProjectSettings {
                    implement: Some("/mine {issue}".to_owned()),
                    // Nothing is listed: the defaults must not come back.
                    checks: Vec::new(),
                    ..ProjectSettings::default()
                },
            )]),
        }
    }

    #[test]
    fn the_data_root_is_in_the_profile_unless_named() {
        let some = |text: &str| Some(OsString::from(text));
        let profile = || some(r"C:\Users\me");
        let expect = |path: &str| Some(PathBuf::from(path));
        assert_eq!(
            root(None, profile(), false),
            expect(r"C:\Users\me\.afterhours")
        );
        assert_eq!(
            root(some(""), profile(), true),
            expect(r"C:\Users\me\.afterhours-dev")
        );
        assert_eq!(root(some(r"D:\x"), profile(), false), expect(r"D:\x"));
        assert_eq!(root(some(r"D:\x"), None, true), expect(r"D:\x"));
        assert_eq!(root(None, None, false), None);
    }

    #[test]
    fn each_data_root_has_an_app_of_its_own() {
        let instance = |root: &str| instance(Path::new(root), Some(r"C:\Users\me".into()));
        assert_eq!(instance(r"C:\Users\me\.afterhours"), None);
        let dev = instance(r"C:\Users\Me\.afterhours-dev");
        assert_eq!(dev.as_deref(), Some("dev"));
        let trial = instance(r"D:\trial");
        assert_eq!(trial.as_deref(), Some("at-7cea7484e7fb3103"));
        assert_eq!(trial, instance(r"d:\Trial"));
        assert_ne!(trial, instance(r"D:\trial2"));
        assert_eq!(trial, instance(r"D:\trial\"), "one folder, one app");
        assert_eq!(instance(r"C:\Users\me\.afterhours\"), None);
    }

    #[test]
    fn a_repository_has_one_folder_however_it_is_spelled() {
        let home = Home::at("root");
        let folder = Path::new("root").join("projects").join("me__my.engine");
        assert_eq!(home.project("Me/My.Engine"), folder);
        assert_eq!(home.project("me/my.engine"), folder);
        assert_ne!(home.project("me/my_engine"), folder);
    }

    #[test]
    fn one_app_at_a_time_has_the_data_root() {
        let (_dir, home) = home();
        let first = home.lock().unwrap();
        assert!(first.is_some());
        assert!(home.lock().unwrap().is_none(), "another one has it");
        drop(first);
        assert!(home.lock().unwrap().is_some(), "it is free again");
        assert!(home.lock().unwrap().is_some(), "the last lock was dropped");
    }

    #[test]
    fn a_start_waits_for_an_app_that_ends() {
        let (_dir, home) = home();
        let last = home.lock().unwrap();
        let ending = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(last);
        });
        let next = home.lock_within(Duration::from_secs(20)).unwrap();
        assert!(next.is_some());
        ending.join().unwrap();
        let third = home.lock_within(Duration::from_millis(100)).unwrap();
        assert!(third.is_none(), "it does not end");
    }

    #[test]
    fn the_app_file_reads_back_and_leaves_nothing_beside_it() {
        let (_dir, home) = home();
        assert_eq!(home.load().unwrap(), AppFile::default());
        home.save(&AppFile::default()).unwrap();
        home.save(&two_projects()).unwrap();
        assert_eq!(home.load().unwrap(), two_projects());
        let names: Vec<_> = fs::read_dir(home.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["app.json"]);
    }

    #[test]
    fn unknown_and_missing_fields_of_the_app_file_do_no_harm() {
        let (_dir, home) = home();
        fs::create_dir_all(home.root()).unwrap();
        let text = "\u{FEFF}{ \"theme\": 3, \"projects\": [{ \"folder\": \"C:/x\", \"pin\": 1 }] }";
        fs::write(home.app_file(), text).unwrap();
        let app = home.load().unwrap();
        assert_eq!(app.projects.len(), 1);
        assert_eq!(app.projects[0].folder, Path::new("C:/x"));
        assert_eq!(app.projects[0].settings, ProjectSettings::default());
        assert_eq!(app.at_once, DEFAULT_AT_ONCE);
        assert!(app.notifications);
    }

    #[test]
    fn an_unreadable_app_file_is_kept_aside() {
        let (_dir, home) = home();
        let aside = home.root().join("app.json.bad");
        fs::create_dir_all(home.root()).unwrap();
        for broken in ["{ \"projects\": [", "", "[]\0"] {
            fs::write(home.app_file(), broken).unwrap();
            assert_eq!(home.load().unwrap(), AppFile::default());
            assert_eq!(fs::read_to_string(&aside).unwrap(), broken);
            assert!(!home.app_file().exists());
            home.save(&two_projects()).unwrap();
            assert_eq!(home.load().unwrap(), two_projects());
        }
    }

    #[test]
    fn an_app_file_that_is_held_by_another_program_is_not_taken_for_empty() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let (_dir, home) = home();
        home.save(&two_projects()).unwrap();
        let alone = File::options()
            .read(true)
            .share_mode(0)
            .open(home.app_file())
            .unwrap();
        assert!(home.load().is_err());
        drop(alone);
        assert_eq!(home.load().unwrap(), two_projects());
    }

    /// Virus scanners, backups and editors hold a file for a moment.
    #[test]
    fn a_program_that_holds_the_app_file_for_a_moment_does_no_harm() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let (_dir, home) = home();
        home.save(&AppFile::default()).unwrap();
        let hold = |sharing: u32| {
            let mut options = File::options();
            let file = options.read(true).share_mode(sharing);
            let file = file.open(home.app_file()).unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                drop(file);
            })
        };
        // Others may read it, but not replace it.
        const FILE_SHARE_READ: u32 = 1;
        let holder = hold(FILE_SHARE_READ);
        home.save(&two_projects()).unwrap();
        holder.join().unwrap();
        let holder = hold(0);
        assert_eq!(home.load().unwrap(), two_projects());
        holder.join().unwrap();
    }

    #[test]
    fn a_nearly_full_drive_is_a_problem() {
        let folder = Path::new(r"D:\work\engine.worktrees");
        assert_eq!(too_full(MIN_FREE, folder), None);
        let problem = too_full(MIN_FREE - 1, folder).unwrap();
        assert_eq!(problem.kind, ProblemKind::DiskFull);
        assert_eq!(
            problem.text,
            "Only 4.9 GB are free on D:, new issues need 5 GB."
        );
        let text = too_full(0, folder).unwrap().text;
        assert!(text.starts_with("Only 0.0 GB are free on D:"), "{text}");
    }

    #[test]
    fn the_drive_is_asked_before_the_first_worktree_is_there() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_space(dir.path()).unwrap() > 0);
        assert!(free_space(&dir.path().join("no such")).is_err());
        // The checkout itself may be gone too: the drive is still there.
        let gone = dir.path().join("gone").join("engine");
        let free = free_space(dir.path()).unwrap();
        assert_eq!(disk_problem(&gone).is_some(), free < MIN_FREE);
        assert_eq!(disk_problem(Path::new(r"\\?\Q:\none\engine")), None);
    }
}
