//! All open projects together: what the window shows of them, what is asked of them, and what
//! they share, such as the sign-ins, the number of sessions and the file with the projects of
//! last time. It knows nothing of Tauri; `shell.rs` hands on to [`Host`].
//!
//! Everything that changes calls [`Shared::changed`]. One task then makes the new [`AppState`],
//! at most every [`EVERY`], and has `app.json` saved when that changed, so nothing is ever
//! forgotten and nobody has to remember to save.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Context;
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;

use crate::clock::now_unix;
use crate::folder::Folder;
use crate::home::{AppFile, Home, Lock, SavedProject};
use crate::launch::{self, Autostart};
use crate::machine::{MOST_AT_ONCE, Machine};
use crate::model::{
    Act, ActError, ActErrorKind, Activity, AppState, Claude, Fix, IssueRow, Problem, ProblemKind,
    Project as Shown, ProjectSettings, Subject, Turn, TurnKind, Work,
};
use crate::project::{EVERY, Engine, Project, Shared, View, check_settings, closed, rejected};
use crate::tools::{Account, Tools};
use crate::transcript;

/// How often everything is looked at again: whether a problem is gone, or a folder.
const LOOK_EVERY: Duration = Duration::from_secs(15);
/// How often `claude` is asked when all is well: its sign-in ends some day.
const ASK_CLAUDE_EVERY: Duration = Duration::from_secs(60 * 60);
/// How long the owner may take to sign in to Claude again before the old sign-in ends.
const SIGNING_IN: Duration = Duration::from_secs(10 * 60);
/// How soon a session tries the new sign-in meanwhile. `claude auth status` may have liked the
/// old one, too, so nothing else shows that it is there.
const TRY_SIGN_IN: Duration = Duration::from_secs(60);
/// The button of a problem answers after that long, also when the look still goes on.
const PATIENCE: Duration = Duration::from_secs(5);
/// GitHub or Claude out of reach waits for the owner only after that many seconds. The network goes
/// for a moment now and then, and it is not there yet right after signing in to Windows.
const OFFLINE_PATIENCE: u64 = 5 * 60;
/// The owner was gone only after that many seconds without the window in front of them. Before,
/// they read a pull request in the browser, often one the window itself sent them to.
const GONE_AFTER: u64 = 30 * 60;

/// What the host stands on.
pub struct Parts {
    pub home: Home,
    /// Shows that no other app has the data root. The host gives it back when it closes.
    pub lock: Lock,
    /// The folder with the plugin that sessions load.
    pub plugin: PathBuf,
    pub tools: Arc<dyn Tools>,
    pub engine: Arc<dyn Engine>,
    pub autostart: Arc<dyn Autostart>,
    /// What Windows starts.
    pub exe: PathBuf,
}

/// See the module's text. Cheap to clone; all clones are the same.
#[derive(Clone)]
pub struct Host(Arc<Inner>);

/// Follows what the window shows. It gives copies only: whoever borrowed the state while asking
/// the window something would stop the app for good, because the window's thread may just wait
/// for the state.
pub struct States(watch::Receiver<AppState>);

impl States {
    /// The newest state, which is known from then on.
    pub fn now(&mut self) -> AppState {
        self.0.borrow_and_update().clone()
    }

    /// Waits until there is one that is not known. `false` when none will come any more.
    pub async fn changed(&mut self) -> bool {
        self.0.changed().await.is_ok()
    }
}

struct Inner {
    shared: Arc<Shared>,
    /// In the order the owner opened them.
    projects: Mutex<Vec<Arc<Project>>>,
    options: Mutex<Options>,
    state: watch::Sender<AppState>,
    /// Something runs, so the PC has to stay awake.
    runs: watch::Sender<bool>,
    /// `app.json` may be older than what it should hold.
    unsaved: Notify,
    /// Since when each problem stands.
    stands: Mutex<Stands>,
    /// Held while a project is opened or closed, so that none is there twice.
    doors: tokio::sync::Mutex<()>,
    /// What `app.json` holds. Held while it is written.
    saved: Mutex<AppFile>,
    autostart: Arc<dyn Autostart>,
    exe: PathBuf,
    /// When `claude` was asked the last time. Held while it is asked.
    claude: tokio::sync::Mutex<Option<Instant>>,
    /// The owner opened the sign-in to Claude and may be through any moment until then.
    signing_in: Mutex<Option<Instant>>,
    /// Since when the window is not in front of the owner, in Unix seconds.
    away: Mutex<Option<u64>>,
    closing: watch::Sender<bool>,
    tasks: Mutex<Vec<AbortHandle>>,
    lock: Mutex<Option<Lock>>,
}

struct Options {
    notifications: bool,
    hint_shown: bool,
    /// See [`AppFile::closed`].
    closed: BTreeMap<String, ProjectSettings>,
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    // What a panic left behind is still the best there is to save.
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Host {
    /// Opens the projects of last time. They are in [`Host::now`] at once and start side by
    /// side after. Needs a tokio runtime around it.
    pub fn start(parts: Parts) -> anyhow::Result<Self> {
        let file = parts.home.load()?;
        let shared = Arc::new(Shared::new(
            parts.home,
            parts.plugin,
            Machine::new(file.at_once),
            parts.tools,
            parts.engine,
            file.left_at,
        ));
        let host = Self(Arc::new(Inner {
            projects: Mutex::new(projects_of_last_time(&shared, &file.projects)),
            shared,
            options: Mutex::new(Options {
                notifications: file.notifications,
                hint_shown: file.hint_shown,
                closed: file.closed.clone(),
            }),
            state: watch::Sender::default(),
            runs: watch::Sender::new(false),
            unsaved: Notify::new(),
            stands: Mutex::default(),
            doors: tokio::sync::Mutex::default(),
            saved: Mutex::new(file),
            autostart: parts.autostart,
            exe: parts.exe,
            claude: tokio::sync::Mutex::default(),
            signing_in: Mutex::default(),
            away: Mutex::default(),
            closing: watch::Sender::new(false),
            tasks: Mutex::default(),
            lock: Mutex::new(Some(parts.lock)),
        }));
        host.publish();
        let now = Instant::now();
        for project in host.projects() {
            tokio::spawn(async move { project.start(now).await });
        }
        let asking = host.clone();
        tokio::spawn(async move { asking.ask_claude(now).await });
        let tasks = [
            tokio::spawn(host.clone().keep_publishing()).abort_handle(),
            tokio::spawn(host.clone().keep_saving()).abort_handle(),
            tokio::spawn(host.clone().keep_looking()).abort_handle(),
        ];
        lock(&host.0.tasks).extend(tasks);
        Ok(host)
    }

    /// What the window shows now.
    pub fn now(&self) -> AppState {
        self.0.state.borrow().clone()
    }

    /// What the window shows after every change.
    pub fn states(&self) -> States {
        States(self.0.state.subscribe())
    }

    /// Whether something runs, for [`crate::awake`].
    pub fn runs(&self) -> watch::Receiver<bool> {
        self.0.runs.subscribe()
    }

    fn projects(&self) -> Vec<Arc<Project>> {
        lock(&self.0.projects).clone()
    }

    fn project(&self, id: &str) -> Result<Arc<Project>, ActError> {
        let projects = lock(&self.0.projects);
        let project = projects.iter().find(|project| project.id() == id);
        project.cloned().ok_or_else(closed)
    }

    fn changed(&self) {
        self.0.shared.changed.notify_one();
    }

    // The projects.

    /// Opens the project of a folder and gives its id; one whose repository is open already is
    /// only named. A folder that is no project is refused with the reason.
    pub async fn open_folder(&self, folder: PathBuf) -> Result<String, ActError> {
        let _one = self.0.doors.lock().await;
        let found = self.look_into(&folder).await?;
        let repo = found.repo.map_err(|problem| rejected(problem.text))?;
        if let Ok(project) = self.project(&repo.to_lowercase()) {
            let old = project.folder();
            // Another checkout of the same repository counts only once the first is gone.
            if old != found.path {
                let old = self.look_into(&old).await?;
                if !old.repo.is_ok_and(|old| old.eq_ignore_ascii_case(&repo)) {
                    tokio::spawn(async move { project.move_to(found.path).await });
                }
            }
            return Ok(repo.to_lowercase());
        }
        // It may go on at once, so it needs the settings it had before it was closed.
        let settings = lock(&self.0.options).closed.remove(&repo.to_lowercase());
        let project = Project::new(
            Arc::clone(&self.0.shared),
            repo,
            SavedProject {
                folder: found.path,
                settings: settings.unwrap_or_default(),
                ..SavedProject::default()
            },
        );
        let id = project.id().to_owned();
        lock(&self.0.projects).push(Arc::clone(&project));
        self.publish();
        self.changed();
        tokio::spawn(async move { project.start(Instant::now()).await });
        Ok(id)
    }

    /// Opens the folder a shell stood in, if it is in a checkout.
    pub async fn open_here(&self, folder: PathBuf) -> Result<Option<String>, ActError> {
        let found = self.0.shared.tools.folder(&folder).await;
        match found.repo {
            Err(problem) if problem.kind != ProblemKind::NoRemote => Ok(None),
            _ => self.open_folder(folder).await.map(Some),
        }
    }

    /// The owner says where the project's folder is now.
    pub async fn move_project(&self, id: &str, folder: PathBuf) -> Result<(), ActError> {
        let _one = self.0.doors.lock().await;
        let project = self.project(id)?;
        let found = self.look_into(&folder).await?;
        let repo = found.repo.map_err(|problem| rejected(problem.text))?;
        if repo.to_lowercase() != id {
            return Err(rejected(format!(
                "{} belongs to {repo}. Open it as a project of its own.",
                found.path.display()
            )));
        }
        tokio::spawn(async move { project.move_to(found.path).await });
        Ok(())
    }

    /// Ends the project's sessions and takes it off the list. Its run log and its settings stay,
    /// so it goes on where it was when it is opened again.
    pub async fn close_project(&self, id: &str) -> Result<(), ActError> {
        let _one = self.0.doors.lock().await;
        let project = self.project(id)?;
        let settings = project.settings();
        if settings != ProjectSettings::default() {
            lock(&self.0.options).closed.insert(id.to_owned(), settings);
        }
        lock(&self.0.projects).retain(|other| other.id() != id);
        self.changed();
        project.close().await;
        Ok(())
    }

    /// What a folder is. A drive on the network may take its time, and closing does not wait for
    /// it.
    async fn look_into(&self, folder: &Path) -> Result<Folder, ActError> {
        let mut closing = self.0.closing.subscribe();
        tokio::select! {
            biased;
            _ = closing.wait_for(|closing| *closing) => Err(closed()),
            found = self.0.shared.tools.folder(folder) => Ok(found),
        }
    }

    // What the owner does.

    pub async fn act(&self, id: &str, act: Act) -> Result<(), ActError> {
        if *self.0.closing.borrow() {
            return Err(closed());
        }
        let project = self.project(id)?;
        match act {
            Act::Settings { settings } => self.set_settings(&project, settings).await,
            Act::Fix { fix } => self.fix(project, fix).await,
            Act::StopNow => project.stop_now().await,
            Act::OpenWorktree { issue, editor } => {
                let folder = project.worktree(issue)?;
                let shown = self.0.shared.tools.show(&folder, editor).await;
                shown.map_err(|error| rejected(format!("{error:#}")))
            }
            act => {
                let begins = matches!(
                    act,
                    Act::Run { .. } | Act::RunIssue { .. } | Act::ResumeProject
                );
                project.act(act).await?;
                if begins {
                    let host = self.clone();
                    tokio::spawn(async move { host.ask_claude(Instant::now()).await });
                }
                Ok(())
            }
        }
    }

    async fn set_settings(
        &self,
        project: &Project,
        settings: ProjectSettings,
    ) -> Result<(), ActError> {
        let settings = check_settings(settings)?;
        let before = project.settings();
        project.set_settings(settings);
        self.save().await.map_err(|error| {
            project.set_settings(before);
            ActError {
                kind: ActErrorKind::Storage,
                text: format!("The settings are not saved: {error:#}"),
            }
        })
    }

    async fn fix(&self, project: Arc<Project>, fix: Fix) -> Result<(), ActError> {
        let account = match fix {
            Fix::SignInGithub => Account::Github,
            Fix::SignInClaude => Account::Claude,
            Fix::Retry => return self.retry(project).await,
            // The window has the owner pick one and calls `move_project`.
            Fix::ChooseFolder => return Err(rejected("Choose the folder in the window.")),
        };
        if account == Account::Claude {
            *lock(&self.0.signing_in) = Some(Instant::now() + SIGNING_IN);
        }
        let opened = self.0.shared.tools.sign_in(account).await;
        opened.map_err(|error| rejected(format!("{error:#}")))
    }

    async fn retry(&self, project: Arc<Project>) -> Result<(), ActError> {
        let host = self.clone();
        let look = tokio::spawn(async move {
            let (looked, ()) = tokio::join!(project.retry(), host.ask_claude(Instant::now()));
            // The owner wants it tried, whatever sessions found.
            host.0.shared.machine.try_anew();
            looked
        });
        match tokio::time::timeout(PATIENCE, look).await {
            Ok(Ok(looked)) => looked,
            // It goes on, and what it finds shows by itself.
            Ok(Err(_)) | Err(_) => Ok(()),
        }
    }

    pub async fn set_at_once(&self, n: u32) -> Result<(), ActError> {
        self.0.shared.machine.set_at_once(n);
        self.changed();
        Ok(())
    }

    pub async fn set_notifications(&self, on: bool) -> Result<(), ActError> {
        lock(&self.0.options).notifications = on;
        self.changed();
        Ok(())
    }

    /// Pauses every project that works.
    pub async fn pause_all(&self) -> Result<(), ActError> {
        let paused = self.with_all(|project| async move { project.pause_together().await });
        for paused in paused.await {
            paused?;
        }
        Ok(())
    }

    /// Lets those go on that [`Host::pause_all`] paused. One the owner paused by itself stays
    /// paused.
    pub async fn resume_all(&self) -> Result<(), ActError> {
        let resumed = self.with_all(|project| async move { project.resume_together().await });
        let mut any = false;
        for resumed in resumed.await {
            any |= resumed?;
        }
        if any {
            return Ok(());
        }
        Err(rejected(
            "No project was paused by \"Pause all\". Resume each one by itself.",
        ))
    }

    /// Does something with all projects side by side.
    async fn with_all<T: Send + 'static, F: Future<Output = T> + Send + 'static>(
        &self,
        does: impl Fn(Arc<Project>) -> F,
    ) -> Vec<T> {
        let all: JoinSet<T> = self.projects().into_iter().map(does).collect();
        all.join_all().await
    }

    /// Where a transcript is that the window wants to follow.
    pub fn transcript(&self, id: &str, issue: u64, file: &str) -> Result<PathBuf, ActError> {
        let project = self.project(id)?;
        if !transcript::is_name(file) {
            return Err(rejected("This is no transcript of afterhours."));
        }
        Ok(transcript::path(&project.data(), issue, file))
    }

    /// The window came to the front or left it. "Since you left" begins when it leaves, but only
    /// once the owner is gone for a while ([`since_you_left`]), and stays as it is while they
    /// look.
    pub fn focused(&self, focused: bool) {
        let shared = &self.0.shared;
        if shared.looking.send_replace(focused) == focused {
            return;
        }
        self.look_who_left();
        *lock(&self.0.away) = (!focused).then(now_unix);
        for project in self.projects() {
            project.focused(focused);
        }
        self.changed();
    }

    /// Has "Since you left" begin anew when the owner is gone for long enough.
    fn look_who_left(&self) {
        let away = *lock(&self.0.away);
        self.0.shared.left_at.send_if_modified(|left_at| {
            let new = since_you_left(*left_at, away, now_unix());
            std::mem::replace(left_at, new) != new
        });
    }

    /// Whether the owner has yet to be told that work goes on in the tray.
    pub fn first_time_in_tray(&self) -> bool {
        let shown = std::mem::replace(&mut lock(&self.0.options).hint_shown, true);
        self.changed();
        !shown
    }

    /// Ends all sessions side by side and saves. Whatever hangs is left behind: see
    /// [`Project::close`]. A second call waits for the first.
    pub async fn close(&self) {
        self.0.closing.send_replace(true);
        let _one = self.0.doors.lock().await;
        if lock(&self.0.lock).is_none() {
            return;
        }
        for task in lock(&self.0.tasks).drain(..) {
            task.abort();
        }
        self.with_all(|project| async move { project.close().await })
            .await;
        let shared = &self.0.shared;
        // Whoever ends the app leaves, or did when they last looked at it.
        let left = match *shared.looking.borrow() {
            true => Some(now_unix()),
            false => *lock(&self.0.away),
        };
        if left.is_some() {
            shared.left_at.send_replace(left);
        }
        if let Err(error) = self.save().await {
            tracing::error!("{error:#}");
        }
        tracing::info!("closed");
        lock(&self.0.lock).take();
    }

    // What goes on by itself.

    async fn keep_looking(self) {
        let mut ticks = tokio::time::interval_at(Instant::now() + LOOK_EVERY, LOOK_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            self.look_who_left();
            let now = Instant::now();
            // Nobody waits for them: one that hangs keeps no other from being looked at.
            for project in self.projects() {
                tokio::spawn(async move { project.look(now).await });
            }
            if self.claude_in_doubt(now).await {
                self.ask_claude(now).await;
            }
            // Some of what is shown depends on the time.
            self.changed();
        }
    }

    async fn claude_in_doubt(&self, now: Instant) -> bool {
        let last = *self.0.claude.lock().await;
        // It looks at this PC only, so it cannot say whether Claude answers again.
        let problem = self.0.shared.machine.claude().problem;
        problem.is_some_and(|problem| problem.kind != ProblemKind::Offline)
            || self.is_signing_in(now)
            || last.is_none_or(|last| now >= last + ASK_CLAUDE_EVERY)
    }

    fn is_signing_in(&self, now: Instant) -> bool {
        lock(&self.0.signing_in).is_some_and(|until| now < until)
    }

    /// Asks `claude` whether it is signed in, unless it was asked since `asked`.
    async fn ask_claude(&self, asked: Instant) {
        let mut last = self.0.claude.lock().await;
        if last.is_some_and(|last| last >= asked) {
            return;
        }
        *last = Some(Instant::now());
        let shared = &self.0.shared;
        let sign_in = shared.tools.claude().await;
        shared.machine.signed_in(sign_in.problem, sign_in.ends);
        if self.is_signing_in(Instant::now()) {
            shared.machine.try_within(TRY_SIGN_IN);
        }
    }

    async fn keep_publishing(self) {
        let mut machine = self.0.shared.machine.watch();
        let mut wanted = None;
        let mut starts = None;
        let mut failed = now_unix();
        loop {
            self.publish();
            // It may be the sign-in: a session that ends for it does not say so.
            let last = last_failure(&self.0.state.borrow());
            if last > failed {
                failed = last;
                let host = self.clone();
                tokio::spawn(async move { host.ask_claude(Instant::now()).await });
            }
            let file = self.file();
            let on = file.projects.iter().any(is_on);
            if starts != Some(on) {
                starts = Some(on);
                self.set_autostart(on);
            }
            if wanted.as_ref() != Some(&file) {
                wanted = Some(file);
                self.0.unsaved.notify_one();
            }
            tokio::time::sleep(EVERY).await;
            let reset = until_reset(self.0.shared.machine.claude().limited_until, now_unix());
            tokio::select! {
                () = self.0.shared.changed.notified() => {}
                () = machine.changed() => {}
                // Nothing changes then, but the limit is no news any more.
                () = tokio::time::sleep(reset.unwrap_or_default()), if reset.is_some() => {}
            }
        }
    }

    /// Writes `app.json` after each change. One that cannot be written is tried again until it
    /// can, and nothing the window shows waits for it.
    async fn keep_saving(self) {
        let mut failing = false;
        loop {
            let saved = self.save().await;
            if let Err(error) = &saved
                && !failing
            {
                tracing::warn!("{error:#}");
            }
            failing = saved.is_err();
            tokio::select! {
                () = self.0.unsaved.notified() => {}
                () = tokio::time::sleep(LOOK_EVERY), if failing => {}
            }
        }
    }

    fn set_autostart(&self, on: bool) {
        let entry = self.0.autostart.as_ref();
        if let Err(error) = launch::set_autostart(entry, &self.0.exe, on) {
            tracing::warn!("cannot change whether Windows starts afterhours: {error}");
        }
    }

    fn publish(&self) {
        let new = self.compose();
        self.0.runs.send_if_modified(|runs| {
            let now = something_runs(&new);
            std::mem::replace(runs, now) != now
        });
        self.0.state.send_if_modified(|state| {
            let changed = *state != new;
            if changed {
                *state = new;
            }
            changed
        });
    }

    fn compose(&self) -> AppState {
        let projects = self.projects();
        let mut saved = projects.iter().map(|project| project.saved());
        let paused_together = saved.any(|project| project.paused_together);
        let views = projects.iter().map(|project| project.shown()).collect();
        let shared = &self.0.shared;
        let claude = shared.machine.claude();
        let mut stands = lock(&self.0.stands);
        let (projects, turns, working) = merge(views, &claude, &mut stands, now_unix());
        AppState {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            projects,
            turns,
            working,
            at_once: shared.machine.at_once(),
            most_at_once: MOST_AT_ONCE,
            claude,
            notifications: lock(&self.0.options).notifications,
            paused_together,
            left_at: *shared.left_at.borrow(),
        }
    }

    /// What `app.json` should hold now.
    fn file(&self) -> AppFile {
        let shared = &self.0.shared;
        let options = lock(&self.0.options);
        AppFile {
            projects: self
                .projects()
                .iter()
                .map(|project| project.saved())
                .collect(),
            at_once: shared.machine.at_once(),
            notifications: options.notifications,
            left_at: *shared.left_at.borrow(),
            hint_shown: options.hint_shown,
            closed: options.closed.clone(),
        }
    }

    async fn save(&self) -> anyhow::Result<()> {
        let host = self.clone();
        // What is written is read only once nobody else writes, so an old one never comes last.
        let write = move || {
            let mut saved = lock(&host.0.saved);
            let file = host.file();
            if *saved != file {
                host.0.shared.home.save(&file)?;
                *saved = file;
            }
            anyhow::Ok(())
        };
        tokio::task::spawn_blocking(write)
            .await
            .context("cannot save")?
    }
}

fn projects_of_last_time(shared: &Arc<Shared>, saved: &[SavedProject]) -> Vec<Arc<Project>> {
    let mut projects: Vec<Arc<Project>> = Vec::new();
    for saved in saved {
        let Some(repo) = saved.repo.clone() else {
            tracing::warn!("{} has no repository", saved.folder.display());
            continue;
        };
        // Two drivers must never share a run log, whatever the file says.
        if !projects
            .iter()
            .any(|project| project.id() == repo.to_lowercase())
        {
            projects.push(Project::new(Arc::clone(shared), repo, saved.clone()));
        }
    }
    projects
}

/// Whether Windows has to start afterhours for this project. A paused one counts: something may
/// wait there for the owner.
fn is_on(project: &SavedProject) -> bool {
    project.activity != Activity::Off
}

/// When something failed the last time, or 0.
fn last_failure(state: &AppState) -> u64 {
    let failed = state.turns.iter();
    let failed = failed.filter(|turn| turn.kind == TurnKind::Failed);
    failed.map(|turn| turn.since).max().unwrap_or_default()
}

/// How long until the limit is over, if there is one.
fn until_reset(limited_until: Option<u64>, now: u64) -> Option<Duration> {
    limited_until.map(|until| Duration::from_secs(until.saturating_sub(now) + 1))
}

// The rules.

/// When "Since you left" begins: at `earlier` until the owner, who is `away` since then, is gone
/// for [`GONE_AFTER`].
fn since_you_left(earlier: Option<u64>, away: Option<u64>, now: u64) -> Option<u64> {
    away.filter(|away| now >= away + GONE_AFTER).or(earlier)
}

/// Since when each problem stands, by its project's id. What concerns the whole PC has none.
type Stands = HashMap<(Option<String>, ProblemKind), u64>;

/// Puts the views of all projects together.
fn merge(
    views: Vec<View>,
    claude: &Claude,
    stands: &mut Stands,
    now: u64,
) -> (Vec<Shown>, Vec<Turn>, Vec<Work>) {
    let mut projects = Vec::new();
    let mut turns = Vec::new();
    let mut working = Vec::new();
    for view in views {
        projects.push(view.project);
        turns.extend(view.turns);
        working.extend(view.working);
    }
    turns.extend(problem_turns(
        &projects,
        claude.problem.as_ref(),
        stands,
        now,
    ));
    // Both sorts keep the projects' order among equals.
    turns.sort_by_key(|turn| turn.since);
    working.sort_by_key(|work| work.since);
    (projects, turns, working)
}

/// One turn for each problem. One that concerns the whole PC stands at every project it holds
/// up, but the owner fixes it once, so it is a turn of the first one only.
fn problem_turns(
    projects: &[Shown],
    claude: Option<&Problem>,
    stands: &mut Stands,
    now: u64,
) -> Vec<Turn> {
    let claude = projects.first().zip(claude);
    let theirs = projects.iter().flat_map(|project| {
        project
            .problems
            .iter()
            .map(move |problem| (project, problem))
    });
    let mut still = Stands::new();
    let mut turns = Vec::new();
    for (project, problem) in claude.into_iter().chain(theirs) {
        let place = (!of_the_pc(problem.kind)).then(|| project.id.clone());
        let key = (place, problem.kind);
        if still.contains_key(&key) {
            continue;
        }
        // Never later than now, also when the clock was set back.
        let since = stands.get(&key).copied().unwrap_or(now).min(now);
        still.insert(key, since);
        if problem.kind == ProblemKind::Offline && now < since + OFFLINE_PATIENCE {
            continue;
        }
        turns.push(Turn {
            project: project.id.clone(),
            subject: Subject::Project,
            kind: TurnKind::Problem,
            title: problem.text.clone(),
            reason: None,
            since,
        });
    }
    *stands = still;
    turns
}

fn of_the_pc(problem: ProblemKind) -> bool {
    match problem {
        ProblemKind::NoGit
        | ProblemKind::GhMissing
        | ProblemKind::GhSignedOut
        | ProblemKind::ClaudeMissing
        | ProblemKind::ClaudeSignedOut
        | ProblemKind::Offline
        | ProblemKind::DiskFull => true,
        ProblemKind::FolderGone
        | ProblemKind::NotARepository
        | ProblemKind::NoRemote
        | ProblemKind::NoAccess
        | ProblemKind::Storage => false,
    }
}

/// Whether the PC must stay awake: an issue runs, or a session answers the owner.
pub fn something_runs(state: &AppState) -> bool {
    !state.working.is_empty() || answering(state) > 0
}

/// How many sessions answer the owner. One in a terminal does not count: it is theirs, and goes
/// on without the app.
pub fn answering(state: &AppState) -> usize {
    let answers = |row: &IssueRow| row.talk.as_ref().is_some_and(|talk| !talk.terminal);
    let rows = state.projects.iter().flat_map(|project| {
        let milestones = project.milestones.iter();
        milestones
            .flat_map(|milestone| milestone.issues.iter().chain(&milestone.own))
            .chain(&project.loose)
    });
    rows.filter(|row| answers(row)).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::fake::FakeAutostart;
    use crate::model::{Milestone, Phase, Status, Step, TalkView};
    use crate::project::CLOSE_WITHIN;
    use crate::project::fake::{FakeDriver, FakeEngine};
    use crate::runner::KillSignal;
    use crate::tools::fake::FakeTools;
    use crate::tools::{
        SignIn, claude_offline, claude_signed_out, github_offline, github_signed_out,
    };

    const ENGINE: &str = r"C:\repos\engine";
    const TOOL: &str = r"D:\tool";

    /// A PC with the checkouts of `Me/Engine` and `me/tool`.
    struct World {
        _dir: tempfile::TempDir,
        home: Home,
        tools: Arc<FakeTools>,
        engine: Arc<FakeEngine>,
        autostart: Arc<FakeAutostart>,
    }

    impl World {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let tools = FakeTools::signed_in("me");
            tools.add_checkout(ENGINE, "Me/Engine");
            tools.add_checkout(TOOL, "me/tool");
            Self {
                home: Home::at(dir.path()),
                _dir: dir,
                tools: Arc::new(tools),
                engine: Arc::default(),
                autostart: Arc::default(),
            }
        }

        fn start(&self) -> Host {
            Host::start(Parts {
                home: self.home.clone(),
                lock: self.home.lock().unwrap().expect("another host has it"),
                plugin: "plugin".into(),
                tools: self.tools.clone(),
                engine: self.engine.clone(),
                autostart: self.autostart.clone(),
                exe: "afterhours.exe".into(),
            })
            .unwrap()
        }

        /// A host with both projects open and working.
        async fn both(&self) -> Host {
            let host = self.start();
            for folder in [ENGINE, TOOL] {
                host.open_folder(folder.into()).await.unwrap();
            }
            settle().await;
            for repo in ["Me/Engine", "me/tool"] {
                self.driver(repo).say(works);
            }
            settle().await;
            host
        }

        fn driver(&self, repo: &str) -> Arc<FakeDriver> {
            self.engine.driver(repo)
        }
    }

    /// Lets everything happen that a second brings. The clock stands still, so it takes none.
    async fn settle() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    /// Lets the host look at everything once more.
    async fn a_look() {
        tokio::time::sleep(LOOK_EVERY + Duration::from_secs(1)).await;
    }

    fn works(view: &mut View) {
        view.project.activity = Activity::Working;
    }

    fn now(host: &Host) -> AppState {
        host.now()
    }

    fn ids(host: &Host) -> Vec<String> {
        let state = now(host);
        state
            .projects
            .into_iter()
            .map(|project| project.id)
            .collect()
    }

    fn problems(host: &Host, project: usize) -> Vec<ProblemKind> {
        let state = now(host);
        let problems = state.projects[project].problems.iter();
        problems.map(|problem| problem.kind).collect()
    }

    fn activities(host: &Host) -> Vec<Activity> {
        let state = now(host);
        let projects = state.projects.iter();
        projects.map(|project| project.activity).collect()
    }

    fn problem(kind: ProblemKind) -> Problem {
        Problem {
            kind,
            text: format!("{kind:?}"),
            fix: Some(Fix::Retry),
        }
    }

    fn row(talk: Option<bool>) -> IssueRow {
        IssueRow {
            number: 1,
            title: "t".into(),
            url: String::new(),
            status: Status::Question,
            reason: None,
            question: None,
            since: None,
            step: None,
            pr: None,
            steps: Vec::new(),
            actions: Vec::new(),
            talk: talk.map(|terminal| TalkView {
                transcript: String::new(),
                since: 0,
                terminal,
            }),
        }
    }

    fn turn(title: &str, since: u64) -> Turn {
        Turn {
            project: String::new(),
            subject: Subject::Issue(1),
            kind: TurnKind::Question,
            title: title.into(),
            reason: None,
            since,
        }
    }

    fn work(title: &str, since: u64) -> Work {
        Work {
            project: String::new(),
            subject: Subject::Issue(1),
            title: title.into(),
            step: Step::Implement,
            since,
            now: None,
        }
    }

    // Opening.

    #[tokio::test(start_paused = true)]
    async fn an_opened_folder_shows_its_project_and_is_there_the_next_time() {
        let world = World::new();
        let inside = r"C:\repos\engine\src";
        world
            .tools
            .add_folder(inside, ENGINE, Ok("Me/Engine".into()));
        let host = world.start();
        assert!(now(&host).projects.is_empty());
        let id = host.open_folder(inside.into()).await.unwrap();
        assert_eq!(id, "me/engine");
        // The page looks for it as soon as it has the answer.
        assert_eq!(ids(&host), ["me/engine"]);
        settle().await;
        let state = now(&host);
        let project = &state.projects[0];
        assert_eq!(project.name, "Engine");
        assert_eq!(project.repo.as_deref(), Some("Me/Engine"));
        assert_eq!(project.path, ENGINE);
        let setup = &world.driver("Me/Engine").setup;
        assert_eq!(setup.login, "me");
        assert_eq!(setup.checkout, PathBuf::from(ENGINE));
        assert_eq!(setup.data, world.home.project("me/engine"));

        host.close().await;
        let host = world.start();
        assert_eq!(ids(&host), ["me/engine"]);
        settle().await;
        assert_eq!(world.engine.opened(), ["Me/Engine", "Me/Engine"]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_projects_of_last_time_start_side_by_side_with_one_check_for_all() {
        let world = World::new();
        world.both().await.close().await;
        let checks = (world.tools.github_checks(), world.tools.claude_checks());
        world.tools.set_github_takes(Duration::from_secs(5));
        let host = world.start();
        assert_eq!(ids(&host), ["me/engine", "me/tool"]);
        settle().await;
        assert_eq!(world.engine.opened().len(), 2, "gh still thinks");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(world.engine.opened().len(), 4);
        assert_eq!(world.tools.github_checks(), checks.0 + 1);
        assert_eq!(world.tools.claude_checks(), checks.1 + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_repository_is_only_named_and_keeps_its_folder() {
        let world = World::new();
        let host = world.both().await;
        world.tools.add_checkout(r"C:\second", "me/engine");
        let id = host.open_folder(r"C:\second".into()).await.unwrap();
        settle().await;
        assert_eq!(id, "me/engine");
        assert_eq!(ids(&host).len(), 2);
        assert_eq!(now(&host).projects[0].path, ENGINE);
        assert_eq!(world.engine.opened().len(), 2, "nothing starts anew");
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_repository_takes_the_new_folder_when_its_old_one_is_gone() {
        let world = World::new();
        let host = world.both().await;
        let old = world.driver("Me/Engine");
        world.tools.remove_folder(ENGINE);
        world.tools.add_checkout(r"C:\moved", "Me/Engine");
        host.open_folder(r"C:\moved".into()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(now(&host).projects[0].path, r"C:\moved");
        assert!(old.is_closed(), "it worked in the old folder");
        let checkout = world.driver("Me/Engine").setup.checkout.clone();
        assert_eq!(checkout, PathBuf::from(r"C:\moved"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_folder_that_is_no_project_is_refused_with_the_reason() {
        let world = World::new();
        let host = world.start();
        let reason = problem(ProblemKind::NoRemote);
        world
            .tools
            .add_folder(r"C:\x", r"C:\x", Err(reason.clone()));
        let refused = host.open_folder(r"C:\x".into()).await;
        assert_eq!(refused, Err(rejected(reason.text)));
        settle().await;
        assert!(ids(&host).is_empty());
        assert!(world.home.load().unwrap().projects.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_folder_of_a_shell_opens_only_when_it_is_in_a_checkout() {
        let world = World::new();
        let host = world.start();
        let no = problem(ProblemKind::NotARepository);
        world.tools.add_folder(r"C:\x", r"C:\x", Err(no));
        assert_eq!(host.open_here(r"C:\x".into()).await, Ok(None));
        let opened = host.open_here(TOOL.into()).await;
        assert_eq!(opened, Ok(Some("me/tool".into())));
        let elsewhere = problem(ProblemKind::NoRemote);
        world.tools.add_folder(r"C:\y", r"C:\y", Err(elsewhere));
        assert!(host.open_here(r"C:\y".into()).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_project_whose_folder_is_gone_stays_until_the_owner_says_where_it_is() {
        let world = World::new();
        world.both().await.close().await;
        world.tools.remove_folder(ENGINE);
        let host = world.start();
        settle().await;
        let state = now(&host);
        assert_eq!(state.projects.len(), 2);
        assert_eq!(state.projects[0].problems[0].fix, Some(Fix::ChooseFolder));
        assert!(state.projects[1].problems.is_empty());
        // There is work in it, so the app must not go away for good.
        assert_eq!(state.projects[0].activity, Activity::Working);

        let wrong = host.move_project("me/engine", TOOL.into()).await;
        assert!(wrong.unwrap_err().text.contains("belongs to me/tool"));
        world.tools.add_checkout(r"C:\moved", "Me/Engine");
        let moved = host.move_project("me/engine", r"C:\moved".into()).await;
        assert_eq!(moved, Ok(()));
        settle().await;
        assert!(problems(&host, 0).is_empty());
        assert_eq!(world.engine.opened().len(), 4);
        host.close().await;
        let file = world.home.load().unwrap();
        assert_eq!(file.projects[0].folder, PathBuf::from(r"C:\moved"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_folder_that_holds_another_repository_now_gets_no_driver() {
        let world = World::new();
        world.both().await.close().await;
        world.tools.add_checkout(TOOL, "me/engine");
        let host = world.start();
        settle().await;
        assert_eq!(ids(&host), ["me/engine", "me/tool"]);
        assert_eq!(problems(&host, 1), [ProblemKind::FolderGone]);
        assert_eq!(world.engine.opened().len(), 3, "never two on one run log");
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_project_ends_first_and_opens_again_where_it_was() {
        let world = World::new();
        let host = world.both().await;
        let old = world.driver("me/tool");
        let closing = host.close_project("me/tool");
        let opening = async {
            tokio::task::yield_now().await;
            assert!(!old.is_closed(), "it ends right now");
            let id = host.open_folder(TOOL.into()).await;
            assert!(old.is_closed(), "two would write one run log");
            id
        };
        let (closed, opened) = tokio::join!(closing, opening);
        assert_eq!((closed, opened), (Ok(()), Ok("me/tool".into())));
        settle().await;
        assert_eq!(activities(&host), [Activity::Working, Activity::Working]);
        host.close_project("me/tool").await.unwrap();
        settle().await;
        assert_eq!(world.home.load().unwrap().projects.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_project_keeps_its_settings_for_when_it_opens_again() {
        let world = World::new();
        let host = world.both().await;
        let settings = ProjectSettings {
            prepare: Some("npm ci".to_owned()),
            ..ProjectSettings::default()
        };
        let act = Act::Settings {
            settings: settings.clone(),
        };
        host.act("me/tool", act).await.unwrap();
        host.close_project("me/tool").await.unwrap();
        // Also over a restart of the app.
        host.close().await;
        assert_eq!(world.home.load().unwrap().projects.len(), 1);
        let host = world.start();
        host.open_folder(TOOL.into()).await.unwrap();
        settle().await;
        let of_tool = |host: &Host| host.now().projects[1].settings.clone();
        assert_eq!(of_tool(&host), settings);
        let driver = world.driver("me/tool");
        assert_eq!(*driver.setup.settings.borrow(), settings, "from its start");
        // Once it is open, only its own entry counts.
        host.close().await;
        assert!(world.home.load().unwrap().closed.is_empty());
    }

    // Problems.

    #[tokio::test(start_paused = true)]
    async fn signed_out_of_github_holds_all_projects_and_is_one_turn() {
        let world = World::new();
        world.both().await.close().await;
        world.tools.set_github(Err(github_signed_out()));
        let host = world.start();
        settle().await;
        for project in 0..2 {
            assert_eq!(problems(&host, project), [ProblemKind::GhSignedOut]);
        }
        let state = now(&host);
        assert_eq!(state.turns.len(), 1, "{:?}", state.turns);
        assert_eq!(state.turns[0].subject, Subject::Project);
        assert_eq!(state.turns[0].kind, TurnKind::Problem);
        let refused = host.act("me/tool", Act::Refresh).await;
        assert_eq!(refused, Err(rejected(github_signed_out().text)));

        let fix = Fix::SignInGithub;
        host.act("me/tool", Act::Fix { fix }).await.unwrap();
        assert_eq!(world.tools.opened(), [Account::Github]);
        let checks = world.tools.github_checks();
        a_look().await;
        assert_eq!(world.tools.github_checks(), checks + 1, "one for both");
        assert_eq!(world.engine.opened().len(), 2);
        world.tools.set_github(Ok("me".into()));
        a_look().await;
        assert_eq!(world.engine.opened().len(), 4);
        assert!(now(&host).turns.is_empty());
        assert!(problems(&host, 0).is_empty());
        let checks = world.tools.github_checks();
        a_look().await;
        assert_eq!(world.tools.github_checks(), checks, "all is well");
    }

    #[tokio::test(start_paused = true)]
    async fn a_driver_that_lost_github_reads_again_after_the_sign_in() {
        let world = World::new();
        let host = world.both().await;
        let driver = world.driver("me/tool");
        world.tools.set_github(Err(github_signed_out()));
        driver.say(|view| view.project.problems.push(github_signed_out()));
        a_look().await;
        assert!(driver.acts().is_empty());
        world.tools.set_github(Ok("me".into()));
        a_look().await;
        assert_eq!(driver.acts(), [Act::Refresh]);
        assert_eq!(problems(&host, 1), [ProblemKind::GhSignedOut]);
    }

    #[tokio::test(start_paused = true)]
    async fn signed_out_of_claude_holds_sessions_but_not_the_projects() {
        let world = World::new();
        let out = SignIn {
            problem: Some(claude_signed_out()),
            ends: None,
        };
        world.tools.set_claude(out);
        let host = world.start();
        host.open_folder(ENGINE.into()).await.unwrap();
        host.open_folder(TOOL.into()).await.unwrap();
        settle().await;
        assert_eq!(
            world.engine.opened().len(),
            2,
            "GitHub can be read and merged"
        );
        let state = now(&host);
        assert_eq!(state.claude.problem, Some(claude_signed_out()));
        assert_eq!(state.turns.len(), 1);
        assert!(!world.driver("me/tool").setup.machine.has_room());
        world.tools.set_claude(SignIn::default());
        a_look().await;
        assert_eq!(now(&host).claude.problem, None);
        assert!(now(&host).turns.is_empty());
        let checks = world.tools.claude_checks();
        a_look().await;
        assert_eq!(world.tools.claude_checks(), checks);
    }

    /// `claude auth status` looks at this PC only, so it likes a sign-in that Claude refuses,
    /// and it cannot see an outage.
    #[tokio::test(start_paused = true)]
    async fn a_problem_only_sessions_see_is_one_turn() {
        for problem in [claude_signed_out(), claude_offline()] {
            let world = World::new();
            let host = world.both().await;
            let machine = world.driver("me/tool").setup.machine.clone();
            let session = tokio::spawn({
                let (machine, problem) = (machine.clone(), problem.clone());
                async move {
                    loop {
                        let place = machine.enter(&KillSignal::never(), |_| {}).await;
                        // Claude Code itself tries for a while.
                        tokio::time::sleep(Duration::from_secs(100)).await;
                        let unit = Duration::from_secs(60);
                        place.unwrap().broke(problem.clone(), unit, 1);
                    }
                }
            });
            tokio::time::sleep(Duration::from_secs(101)).await;
            let first = now(&host).turns;
            let at_once = usize::from(problem.kind == ProblemKind::ClaudeSignedOut);
            assert_eq!(first.len(), at_once);
            for _ in 0..8 * 60 * 6 {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let state = now(&host);
                assert_eq!(state.claude.problem.as_ref(), Some(&problem));
                assert_eq!(state.turns, first);
                assert!(!machine.has_room(), "no other project begins meanwhile");
            }
            // The owner put it right and wants it tried now.
            session.abort();
            let fix = Fix::Retry;
            host.act("me/tool", Act::Fix { fix }).await.unwrap();
            settle().await;
            assert_eq!(now(&host).claude.problem, None);
            assert!(now(&host).turns.is_empty());
            assert!(machine.has_room());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_owners_try_again_does_not_wait_for_the_usage_limit_to_reset() {
        let world = World::new();
        let host = world.both().await;
        let machine = world.driver("me/tool").setup.machine.clone();
        machine.limited(now_unix() + 5 * 24 * 3600);
        settle().await;
        assert!(now(&host).claude.limited_until.is_some());
        let fix = Fix::Retry;
        host.act("me/engine", Act::Fix { fix }).await.unwrap();
        settle().await;
        assert_eq!(now(&host).claude.limited_until, None);
        assert!(machine.has_room());
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_sign_in_is_tried_soon_and_the_problem_stands_until_it_works() {
        let world = World::new();
        let host = world.both().await;
        let machine = world.driver("me/tool").setup.machine.clone();
        let never = KillSignal::never();
        let place = machine.enter(&never, |_| {}).await.unwrap();
        // The night was long: the next try is ten minutes away.
        let unit = Duration::from_secs(60);
        place.broke(claude_signed_out(), unit, 9);
        let waiting = tokio::spawn({
            let machine = machine.clone();
            async move { machine.enter(&KillSignal::never(), |_| {}).await }
        });
        settle().await;
        let fix = Fix::SignInClaude;
        host.act("me/tool", Act::Fix { fix }).await.unwrap();
        a_look().await;
        // The owner still types, and the old sign-in looks fine all the time.
        assert_eq!(now(&host).claude.problem, Some(claude_signed_out()));
        assert!(!waiting.is_finished());
        tokio::time::sleep(TRY_SIGN_IN).await;
        assert!(waiting.is_finished());
        assert_eq!(now(&host).claude.problem, Some(claude_signed_out()));
        waiting.await.unwrap().unwrap().done();
        settle().await;
        assert_eq!(now(&host).claude.problem, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_claude_sign_in_that_ends_soon_is_looked_at_again_after_a_new_one() {
        let world = World::new();
        let soon = SignIn {
            problem: None,
            ends: Some(7),
        };
        world.tools.set_claude(soon);
        let host = world.start();
        host.open_folder(TOOL.into()).await.unwrap();
        settle().await;
        assert_eq!(now(&host).claude.sign_in_ends, Some(7));
        let checks = world.tools.claude_checks();
        a_look().await;
        assert_eq!(world.tools.claude_checks(), checks, "it still works");
        let fix = Fix::SignInClaude;
        host.act("me/tool", Act::Fix { fix }).await.unwrap();
        assert_eq!(world.tools.opened(), [Account::Claude]);
        world.tools.set_claude(SignIn::default());
        a_look().await;
        assert_eq!(now(&host).claude.sign_in_ends, None);
        // An app that runs for weeks must hear of the end, too.
        let checks = world.tools.claude_checks();
        tokio::time::sleep(SIGNING_IN + 2 * ASK_CLAUDE_EVERY).await;
        assert!(world.tools.claude_checks() > checks + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_sign_in_opens_at_once_also_while_claude_is_asked() {
        let world = World::new();
        let host = world.both().await;
        world.tools.set_claude_takes(Duration::from_secs(20));
        host.act("me/tool", Act::ResumeProject).await.unwrap();
        settle().await;
        let began = Instant::now();
        let fix = Fix::SignInClaude;
        host.act("me/tool", Act::Fix { fix }).await.unwrap();
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_has_claude_asked_whether_it_is_signed_in() {
        let world = World::new();
        let _host = world.both().await;
        let checks = world.tools.claude_checks();
        let driver = world.driver("me/tool");
        let failed = |since| Turn {
            kind: TurnKind::Failed,
            ..turn("t", since)
        };
        driver.say(|view| view.turns = vec![failed(5)]);
        settle().await;
        assert_eq!(world.tools.claude_checks(), checks, "from before the start");
        let later = now_unix() + 9;
        for _ in 0..2 {
            driver.say(|view| view.turns = vec![failed(5), failed(later)]);
            settle().await;
            assert_eq!(world.tools.claude_checks(), checks + 1);
            driver.say(|view| view.turns.clear());
            settle().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn offline_is_shown_at_once_and_the_project_starts_by_itself() {
        let world = World::new();
        world.both().await.close().await;
        world.tools.set_github(Err(github_offline()));
        let host = world.start();
        settle().await;
        assert_eq!(problems(&host, 0), [ProblemKind::Offline]);
        assert!(now(&host).turns.is_empty(), "the network may just be late");
        assert!(
            world.autostart.entry().is_some(),
            "there is work to go on with"
        );
        world.tools.set_github(Ok("me".into()));
        a_look().await;
        assert!(problems(&host, 0).is_empty());
        assert_eq!(world.engine.opened().len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_drive_is_shown_while_the_project_works() {
        let world = World::new();
        let host = world.both().await;
        world.tools.set_disk(Some(problem(ProblemKind::DiskFull)));
        a_look().await;
        assert_eq!(problems(&host, 0), [ProblemKind::DiskFull]);
        assert_eq!(now(&host).turns.len(), 1);
        assert!(!world.driver("Me/Engine").is_closed());
        world.tools.set_disk(None);
        let fix = Fix::Retry;
        host.act("me/engine", Act::Fix { fix }).await.unwrap();
        settle().await;
        assert!(problems(&host, 0).is_empty());
        assert_eq!(world.driver("Me/Engine").acts(), [Act::Refresh]);
    }

    #[tokio::test(start_paused = true)]
    async fn without_git_bash_nothing_starts() {
        let world = World::new();
        world.tools.set_git_bash(Err(problem(ProblemKind::NoGit)));
        let host = world.start();
        host.open_folder(TOOL.into()).await.unwrap();
        settle().await;
        assert_eq!(problems(&host, 0), [ProblemKind::NoGit]);
        assert!(world.engine.opened().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn one_projects_trouble_is_only_its_own() {
        let world = World::new();
        world.both().await.close().await;
        world
            .engine
            .refuse("me/tool", problem(ProblemKind::Storage));
        world.engine.panic_for(Some("Me/Engine"));
        let host = world.start();
        settle().await;
        assert_eq!(problems(&host, 0), [ProblemKind::Storage]);
        assert_eq!(problems(&host, 1), [ProblemKind::Storage]);
        assert_eq!(now(&host).turns.len(), 2);
        world.engine.refuse_no_more();
        world.engine.panic_for(None);
        a_look().await;
        assert!(problems(&host, 1).is_empty(), "it started by itself");
        assert_eq!(problems(&host, 0), [ProblemKind::Storage]);
        let fix = Fix::Retry;
        host.act("me/engine", Act::Fix { fix }).await.unwrap();
        assert!(host.act("me/engine", Act::Refresh).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_driver_that_broke_starts_again_only_when_the_owner_says_so() {
        let world = World::new();
        let host = world.both().await;
        world.driver("me/tool").break_down();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(problems(&host, 1), [ProblemKind::Storage]);
        assert!(problems(&host, 0).is_empty());
        a_look().await;
        a_look().await;
        assert_eq!(world.engine.opened().len(), 2);
        let fix = Fix::Retry;
        host.act("me/tool", Act::Fix { fix }).await.unwrap();
        settle().await;
        assert_eq!(world.engine.opened().len(), 3);
        assert!(problems(&host, 1).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_driver_that_hangs_holds_up_no_other_project() {
        let world = World::new();
        world.both().await.close().await;
        let trouble = problem(ProblemKind::Storage);
        world.engine.refuse("Me/Engine", trouble);
        let host = world.start();
        settle().await;
        let driver = world.driver("me/tool");
        driver.hang(true);
        driver.say(|view| view.project.problems.push(github_signed_out()));
        a_look().await;
        a_look().await;
        assert_eq!(driver.acts(), [Act::Refresh], "it never answered");
        world.engine.refuse_no_more();
        a_look().await;
        assert!(problems(&host, 0).is_empty());
        assert_eq!(activities(&host), [Activity::Working, Activity::Working]);
    }

    // Acts.

    #[tokio::test(start_paused = true)]
    async fn an_act_goes_to_the_driver_and_its_answer_comes_back() {
        let world = World::new();
        let host = world.both().await;
        let act = Act::Merge {
            pr: 7,
            head: "abc".into(),
            anyway: false,
        };
        let confirm = ActError {
            kind: ActErrorKind::Confirm,
            text: "Its checks still run.".into(),
        };
        let driver = world.driver("me/tool");
        driver.set_answer(Err(confirm.clone()));
        assert_eq!(host.act("me/tool", act.clone()).await, Err(confirm));
        driver.set_answer(Ok(()));
        assert_eq!(host.act("me/tool", act.clone()).await, Ok(()));
        assert_eq!(driver.acts(), [act.clone(), act.clone()]);
        assert!(world.driver("Me/Engine").acts().is_empty());
        assert_eq!(host.act("me/other", act).await, Err(closed()));
        // The page waits for each answer, so there is always one.
        let broken = host.act("me/tool", Act::Take { issue: 0 }).await;
        assert_eq!(broken.unwrap_err().kind, ActErrorKind::Rejected);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_now_ends_the_driver_and_opens_it_paused() {
        let world = World::new();
        let host = world.both().await;
        let old = world.driver("me/tool");
        old.say(|view| view.working.push(work("t", 5)));
        settle().await;
        assert_eq!(now(&host).working.len(), 1);
        host.act("me/tool", Act::StopNow).await.unwrap();
        assert!(old.is_closed());
        settle().await;
        assert_eq!(activities(&host), [Activity::Working, Activity::Paused]);
        assert_eq!(world.engine.opened().len(), 3);
        let error = host.act("me/tool", Act::ResumeProject).await;
        assert_eq!(error, Ok(()));

        // What could not be stored as paused would go on at once.
        let refused = ActError {
            kind: ActErrorKind::Storage,
            text: "The run log is full".into(),
        };
        world.driver("me/tool").set_answer(Err(refused.clone()));
        assert_eq!(host.act("me/tool", Act::StopNow).await, Err(refused));
        a_look().await;
        assert_eq!(world.engine.opened().len(), 3);
        assert_eq!(problems(&host, 1), [ProblemKind::Storage]);
    }

    #[tokio::test(start_paused = true)]
    async fn settings_reach_the_driver_that_runs_and_the_next_one() {
        let world = World::new();
        let host = world.both().await;
        let driver = world.driver("me/tool");
        let set = |implement: &str| Act::Settings {
            settings: ProjectSettings {
                prepare: Some("  ".into()),
                implement: Some(implement.into()),
                gate: Some(" npm test ".into()),
                checks: vec![" .github/** ".into(), " ".into()],
                tests: vec!["tests/**".into(), String::new()],
            },
        };
        let refused = host.act("me/tool", set("/implement")).await;
        assert!(refused.unwrap_err().text.contains("{issue}"));
        host.act("me/tool", set(" /implement {issue} "))
            .await
            .unwrap();
        let wanted = ProjectSettings {
            prepare: None,
            implement: Some("/implement {issue}".into()),
            gate: Some("npm test".into()),
            checks: vec![".github/**".into()],
            tests: vec!["tests/**".into()],
        };
        assert_eq!(*driver.setup.settings.borrow(), wanted);
        assert!(!driver.is_closed(), "what runs goes on");
        assert_eq!(world.home.load().unwrap().projects[1].settings, wanted);
        settle().await;
        assert_eq!(now(&host).projects[1].settings, wanted);
        host.close().await;
        let _host = world.start();
        settle().await;
        assert_eq!(*world.driver("me/tool").setup.settings.borrow(), wanted);
    }

    #[tokio::test(start_paused = true)]
    async fn settings_that_cannot_be_saved_do_not_count() {
        let world = World::new();
        let host = world.both().await;
        std::fs::create_dir(world.home.root().join("app.json.new")).unwrap();
        let settings = ProjectSettings {
            prepare: Some("npm ci".into()),
            ..ProjectSettings::default()
        };
        let refused = host.act("me/tool", Act::Settings { settings }).await;
        assert_eq!(refused.unwrap_err().kind, ActErrorKind::Storage);
        let settings = world.driver("me/tool").setup.settings.borrow().clone();
        assert_eq!(settings, ProjectSettings::default());
    }

    #[tokio::test(start_paused = true)]
    async fn a_worktree_opens_in_explorer_or_vs_code() {
        let world = World::new();
        let host = world.both().await;
        let open = |issue, editor| Act::OpenWorktree { issue, editor };
        host.act("me/tool", open(7, false)).await.unwrap();
        host.act("me/tool", open(8, true)).await.unwrap();
        let shown = world.tools.shown();
        let folder = |issue: &str| PathBuf::from(TOOL).join(issue);
        assert_eq!(shown, [(folder("7"), false), (folder("8"), true)]);
        assert!(host.act("me/tool", open(100, false)).await.is_err());
        assert!(world.driver("me/tool").acts().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn resume_all_lets_only_those_go_on_that_pause_all_paused() {
        let world = World::new();
        let host = world.both().await;
        host.act("me/engine", Act::PauseProject).await.unwrap();
        settle().await;
        host.pause_all().await.unwrap();
        settle().await;
        assert_eq!(activities(&host), [Activity::Paused, Activity::Paused]);
        host.close().await;
        let host = world.start();
        settle().await;
        assert_eq!(activities(&host), [Activity::Paused, Activity::Paused]);
        host.resume_all().await.unwrap();
        settle().await;
        assert_eq!(activities(&host), [Activity::Paused, Activity::Working]);
        assert!(
            host.resume_all().await.is_err(),
            "the owner paused the other"
        );
        assert_eq!(activities(&host), [Activity::Paused, Activity::Working]);
    }

    #[tokio::test(start_paused = true)]
    async fn resume_all_is_offered_only_while_it_would_do_something() {
        let world = World::new();
        let host = world.both().await;
        for id in ["me/engine", "me/tool"] {
            host.act(id, Act::PauseProject).await.unwrap();
        }
        settle().await;
        assert_eq!(activities(&host), [Activity::Paused, Activity::Paused]);
        assert!(!host.now().paused_together, "one by one");
        host.resume_all().await.unwrap_err();
        host.act("me/tool", Act::ResumeProject).await.unwrap();
        settle().await;
        host.pause_all().await.unwrap();
        settle().await;
        assert!(host.now().paused_together);
        host.resume_all().await.unwrap();
        settle().await;
        assert!(!host.now().paused_together);
        assert_eq!(activities(&host), [Activity::Paused, Activity::Working]);
    }

    #[tokio::test(start_paused = true)]
    async fn one_the_owner_let_go_on_and_paused_again_stays_paused() {
        let world = World::new();
        let host = world.both().await;
        host.pause_all().await.unwrap();
        settle().await;
        // It goes on by itself in the driver, e.g. because the owner answered a question.
        world.driver("me/tool").say(works);
        settle().await;
        world
            .driver("me/tool")
            .say(|view| view.project.activity = Activity::Paused);
        settle().await;
        host.resume_all().await.unwrap();
        settle().await;
        assert_eq!(activities(&host), [Activity::Working, Activity::Paused]);
    }

    #[tokio::test(start_paused = true)]
    async fn resume_all_reaches_a_project_that_has_not_started() {
        let world = World::new();
        let host = world.both().await;
        host.pause_all().await.unwrap();
        settle().await;
        host.close().await;
        // The next morning the network is not there yet.
        world.tools.set_github(Err(github_offline()));
        let host = world.start();
        settle().await;
        assert_eq!(activities(&host), [Activity::Paused, Activity::Paused]);
        host.resume_all().await.unwrap();
        settle().await;
        assert_eq!(activities(&host), [Activity::Working, Activity::Working]);
        world.tools.set_github(Ok("me".into()));
        a_look().await;
        for repo in ["Me/Engine", "me/tool"] {
            assert_eq!(world.driver(repo).acts(), [Act::ResumeProject], "{repo}");
        }
        assert_eq!(activities(&host), [Activity::Working, Activity::Working]);
        assert!(host.resume_all().await.is_err(), "nothing is paused now");
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_word_counts_for_a_project_that_has_not_started() {
        let world = World::new();
        world.both().await.close().await;
        world.tools.set_github(Err(github_offline()));
        let host = world.start();
        settle().await;
        host.pause_all().await.unwrap();
        host.resume_all().await.unwrap();
        host.pause_all().await.unwrap();
        settle().await;
        world.tools.set_github(Ok("me".into()));
        a_look().await;
        assert_eq!(world.driver("me/tool").acts(), [Act::PauseProject]);
        assert_eq!(activities(&host), [Activity::Paused, Activity::Paused]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_project_that_was_to_go_on_but_never_started_can_still_go_on_later() {
        let world = World::new();
        let host = world.both().await;
        host.pause_all().await.unwrap();
        settle().await;
        host.close().await;
        world.tools.set_github(Err(github_offline()));
        let host = world.start();
        settle().await;
        host.resume_all().await.unwrap();
        // afterhours ends before the network is back, so the run logs are still paused.
        settle().await;
        host.close().await;
        world.tools.set_github(Ok("me".into()));
        let host = world.start();
        a_look().await;
        assert_eq!(activities(&host), [Activity::Paused, Activity::Paused]);
        host.resume_all().await.unwrap();
        settle().await;
        assert_eq!(activities(&host), [Activity::Working, Activity::Working]);
    }

    #[tokio::test(start_paused = true)]
    async fn pause_all_also_holds_a_project_that_has_not_started() {
        let world = World::new();
        world.both().await.close().await;
        world.tools.set_github(Err(github_offline()));
        let host = world.start();
        settle().await;
        host.pause_all().await.unwrap();
        settle().await;
        assert_eq!(activities(&host), [Activity::Paused, Activity::Paused]);
        world.tools.set_github(Ok("me".into()));
        a_look().await;
        assert_eq!(world.driver("me/tool").acts(), [Act::PauseProject]);
        assert_eq!(activities(&host), [Activity::Paused, Activity::Paused]);
        host.resume_all().await.unwrap();
        settle().await;
        assert_eq!(activities(&host), [Activity::Working, Activity::Working]);
    }

    // What the window shows and what stays.

    #[tokio::test(start_paused = true)]
    async fn many_changes_are_few_updates_and_the_last_one_comes() {
        let world = World::new();
        let host = world.both().await;
        let driver = world.driver("me/tool");
        let mut states = host.states();
        let updates = tokio::spawn(async move {
            let mut updates = 0;
            while states.now().projects[1].default_branch != "499" {
                assert!(states.changed().await);
                updates += 1;
            }
            updates
        });
        for number in 0..500 {
            driver.say(|view| view.project.default_branch = number.to_string());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let updates = updates.await.unwrap();
        assert!((5..=12).contains(&updates), "{updates} in a second");
    }

    #[tokio::test(start_paused = true)]
    async fn since_you_left_begins_when_the_window_loses_the_owner() {
        let world = World::new();
        let host = world.both().await;
        let left = |host: &Host| host.now().left_at;
        assert_eq!(left(&host), None);
        host.focused(true);
        host.focused(true);
        settle().await;
        assert_eq!(left(&host), None, "they look at it");
        host.focused(false);
        settle().await;
        assert_eq!(left(&host), None, "maybe only at GitHub for a moment");
        let driver = world.driver("me/tool");
        assert_eq!(driver.told_of_focus(), [false, true, false]);
        // The clock of the PC does not go on in a test.
        let at = Some(now_unix() - GONE_AFTER);
        *lock(&host.0.away) = at;
        a_look().await;
        assert_eq!(left(&host), at, "since they left, not since it is certain");
        assert_eq!(*driver.setup.left_at.borrow(), at);
        assert_eq!(world.home.load().unwrap().left_at, at);
        host.close().await;

        let mut file = world.home.load().unwrap();
        file.left_at = Some(7);
        world.home.save(&file).unwrap();
        let host = world.start();
        host.focused(true);
        settle().await;
        assert_eq!(left(&host), Some(7), "from before the restart");
        host.close().await;
        assert!(
            world.home.load().unwrap().left_at > Some(7),
            "closing is leaving"
        );
    }

    #[test]
    fn a_look_at_github_is_not_leaving() {
        let night = Some(1_000);
        let left = |away, now| since_you_left(night, away, now);
        assert_eq!(left(None, 90_000), night, "the window is in front");
        assert_eq!(left(Some(90_000), 90_000 + GONE_AFTER - 1), night);
        assert_eq!(left(Some(90_000), 90_000 + GONE_AFTER), Some(90_000));
        assert_eq!(left(Some(90_000), 80_000), night, "the clock was set back");
    }

    #[tokio::test(start_paused = true)]
    async fn who_comes_back_after_a_while_was_gone_since_they_left() {
        let world = World::new();
        let host = world.both().await;
        host.focused(true);
        host.focused(false);
        let at = Some(now_unix() - GONE_AFTER);
        *lock(&host.0.away) = at;
        // Right away, before the next look at the clock: this is what they come back for.
        host.focused(true);
        assert_eq!(*host.0.shared.left_at.borrow(), at);
        host.focused(false);
        host.focused(true);
        assert_eq!(*host.0.shared.left_at.borrow(), at);
        // Who quits from the tray left when they last looked.
        host.focused(false);
        let last = Some(now_unix() - 60);
        *lock(&host.0.away) = last;
        host.close().await;
        assert_eq!(world.home.load().unwrap().left_at, last);
    }

    #[tokio::test(start_paused = true)]
    async fn windows_starts_the_app_exactly_while_something_is_switched_on() {
        let world = World::new();
        let host = world.start();
        host.open_folder(TOOL.into()).await.unwrap();
        settle().await;
        assert_eq!(world.autostart.entry(), None);
        world.driver("me/tool").say(works);
        settle().await;
        let entry = world.autostart.entry();
        assert_eq!(entry.as_deref(), Some("\"afterhours.exe\" --tray"));
        let changes = world.autostart.changes();
        host.close().await;
        assert_eq!(world.autostart.entry(), entry, "to go on the next time");
        let host = world.start();
        settle().await;
        assert_eq!(world.autostart.changes(), changes);
        world
            .driver("me/tool")
            .say(|view| view.project.activity = Activity::Off);
        settle().await;
        assert_eq!(world.autostart.entry(), None);
        host.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_choices_for_the_pc_are_kept() {
        let world = World::new();
        let host = world.both().await;
        host.set_at_once(9).await.unwrap();
        host.set_notifications(false).await.unwrap();
        assert!(host.first_time_in_tray());
        assert!(!host.first_time_in_tray());
        settle().await;
        let state = now(&host);
        assert_eq!((state.at_once, state.most_at_once), (4, 4));
        assert_eq!(world.driver("me/tool").setup.machine.at_once(), 4);
        host.close().await;
        let host = world.start();
        assert!(!now(&host).notifications);
        assert_eq!(now(&host).at_once, 4);
        assert!(!host.first_time_in_tray());
    }

    #[tokio::test(start_paused = true)]
    async fn what_cannot_be_saved_is_tried_again() {
        let world = World::new();
        let host = world.both().await;
        let in_the_way = world.home.root().join("app.json.new");
        std::fs::create_dir(&in_the_way).unwrap();
        host.set_at_once(3).await.unwrap();
        settle().await;
        settle().await;
        assert_eq!(now(&host).at_once, 3, "the window does not wait for it");
        assert_ne!(world.home.load().unwrap().at_once, 3);
        std::fs::remove_dir(&in_the_way).unwrap();
        a_look().await;
        settle().await;
        assert_eq!(world.home.load().unwrap().at_once, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_ends_all_drivers_side_by_side_and_waits_for_none_for_ever() {
        let world = World::new();
        let host = world.both().await;
        assert!(world.home.lock().unwrap().is_none(), "one app at a time");
        let began = Instant::now();
        host.close().await;
        assert!(began.elapsed() < Duration::from_millis(1500));
        assert!(world.driver("me/tool").is_closed());
        assert!(world.driver("Me/Engine").is_closed());
        host.close().await;
        assert_eq!(host.act("me/tool", Act::Refresh).await, Err(closed()));
        assert!(host.open_folder(TOOL.into()).await.is_err());

        let host = world.start();
        settle().await;
        world.driver("me/tool").hang(true);
        let began = Instant::now();
        host.close().await;
        assert!(began.elapsed() <= CLOSE_WITHIN + Duration::from_secs(1));
        assert!(world.driver("Me/Engine").is_closed());
        assert!(world.home.lock().unwrap().is_some());
        assert_eq!(world.home.load().unwrap().projects.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_does_not_wait_for_a_gh_that_hangs() {
        let world = World::new();
        world.both().await.close().await;
        world.tools.set_github_takes(Duration::from_secs(60));
        let host = world.start();
        settle().await;
        let began = Instant::now();
        host.close().await;
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_repository_takes_the_new_folder_when_its_old_one_holds_another() {
        let world = World::new();
        world.both().await.close().await;
        world.tools.add_checkout(TOOL, "me/new");
        world.tools.add_checkout(r"C:\moved", "me/tool");
        let host = world.start();
        settle().await;
        assert_eq!(problems(&host, 1), [ProblemKind::FolderGone]);
        host.open_folder(r"C:\moved".into()).await.unwrap();
        settle().await;
        assert_eq!(now(&host).projects[1].path, r"C:\moved");
        assert!(problems(&host, 1).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn closing_does_not_wait_for_sign_in_checks_that_hang() {
        let world = World::new();
        world.tools.set_github_takes(Duration::from_secs(3600));
        world.tools.set_claude_takes(Duration::from_secs(3600));
        let host = world.start();
        host.open_folder(ENGINE.into()).await.unwrap();
        settle().await;
        let began = Instant::now();
        host.close().await;
        assert!(began.elapsed() <= CLOSE_WITHIN, "{:?}", began.elapsed());
        assert_eq!(world.home.load().unwrap().projects.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_does_not_wait_for_a_folder_that_does_not_answer() {
        let world = World::new();
        let host = world.both().await;
        world.tools.add_checkout(r"\\nas\x", "me/x");
        world.tools.set_folder_takes(Duration::from_secs(3600));
        let opening = tokio::spawn({
            let host = host.clone();
            async move { host.open_folder(r"\\nas\x".into()).await }
        });
        settle().await;
        let began = Instant::now();
        host.close().await;
        assert!(
            began.elapsed() < Duration::from_secs(3),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(opening.await.unwrap(), Err(closed()));
        assert_eq!(world.home.load().unwrap().projects.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_does_not_wait_for_ever_for_a_driver_that_does_not_start() {
        let world = World::new();
        let host = world.both().await;
        world.engine.hang(true);
        world.tools.add_checkout(r"C:\x", "me/x");
        host.open_folder(r"C:\x".into()).await.unwrap();
        settle().await;
        let closing = tokio::spawn({
            let host = host.clone();
            async move { host.close_project("me/x").await }
        });
        settle().await;
        let began = Instant::now();
        host.close().await;
        assert!(began.elapsed() <= 2 * CLOSE_WITHIN, "{:?}", began.elapsed());
        assert!(world.driver("me/tool").is_closed());
        assert_eq!(world.home.load().unwrap().projects.len(), 2);
        closing.await.unwrap().unwrap();
        // It starts after all. Nobody would ever end it.
        world.engine.hang(false);
        settle().await;
        settle().await;
        assert!(world.driver("me/x").is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_repository_never_gets_a_second_driver_while_the_first_does_not_end() {
        let world = World::new();
        let host = world.both().await;
        let drivers = |repo: &str| {
            let opened = world.engine.opened();
            opened.iter().filter(|opened| *opened == repo).count()
        };
        let old = world.driver("me/tool");
        old.hang(true);
        assert!(host.act("me/tool", Act::StopNow).await.is_err());
        let retry = || Act::Fix { fix: Fix::Retry };
        host.act("me/tool", retry()).await.unwrap();
        a_look().await;
        assert_eq!(drivers("me/tool"), 1, "both would write one run log");
        assert_eq!(problems(&host, 1), [ProblemKind::Storage]);
        // Neither does another project of the same repository.
        host.close_project("me/tool").await.unwrap();
        host.open_folder(TOOL.into()).await.unwrap();
        a_look().await;
        assert_eq!(drivers("me/tool"), 1);
        assert_eq!(problems(&host, 1), [ProblemKind::Storage]);
        old.hang(false);
        a_look().await;
        assert!(old.is_closed());
        assert_eq!(drivers("me/tool"), 2);
        assert!(problems(&host, 1).is_empty());

        let engine = world.driver("Me/Engine");
        engine.hang(true);
        world.tools.remove_folder(ENGINE);
        world.tools.add_checkout(r"C:\moved", "Me/Engine");
        host.open_folder(r"C:\moved".into()).await.unwrap();
        tokio::time::sleep(CLOSE_WITHIN * 3).await;
        assert_eq!(drivers("Me/Engine"), 1);
        engine.hang(false);
        a_look().await;
        assert_eq!(drivers("Me/Engine"), 2);
        assert_eq!(
            world.driver("Me/Engine").setup.checkout,
            PathBuf::from(r"C:\moved")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_driver_that_breaks_at_its_end_does_not_keep_the_app_from_closing() {
        let world = World::new();
        let host = world.both().await;
        world.driver("me/tool").panic_at_its_end();
        let closing = tokio::spawn({
            let host = host.clone();
            async move { host.close().await }
        });
        assert!(closing.await.is_ok());
        assert!(world.driver("Me/Engine").is_closed());
        assert!(world.home.lock().unwrap().is_some());

        let host = world.start();
        settle().await;
        world.driver("me/tool").panic_at_its_end();
        let stopped = tokio::spawn({
            let host = host.clone();
            async move { host.act("me/tool", Act::StopNow).await }
        });
        assert!(
            stopped.await.unwrap().is_err(),
            "the page waits for an answer"
        );
        assert!(host.close_project("me/tool").await.is_ok());
        settle().await;
        assert_eq!(ids(&host), ["me/engine"]);
    }

    /// Everything at once, in many orders: a repository never has two drivers, the window always
    /// gets answers, and closing always ends, with nothing left behind that hung only a while.
    #[tokio::test(start_paused = true)]
    async fn whatever_comes_together_a_repository_has_one_driver_and_closing_ends() {
        for seed in 1..=30_u64 {
            // Xorshift: the same orders in every run.
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut pick = move |below: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % below
            };
            let world = World::new();
            world.tools.add_checkout(r"C:\second", "me/engine");
            world.tools.set_github_takes(Duration::from_millis(700));
            let host = world.both().await;
            let mut asked = Vec::new();
            for _ in 0..40 {
                let id = ["me/engine", "me/tool"][pick(2) as usize];
                let folder = [ENGINE, TOOL, r"C:\second"][pick(3) as usize];
                let does = pick(12);
                let one = host.clone();
                asked.push(tokio::spawn(async move {
                    let retry = Act::Fix { fix: Fix::Retry };
                    let _ = match does {
                        0..=2 => one.open_folder(folder.into()).await.map(drop),
                        3 => one.close_project(id).await,
                        4 => one.act(id, Act::StopNow).await,
                        5 => one.act(id, retry).await,
                        6 => one.pause_all().await,
                        7 => one.resume_all().await,
                        8 => one.move_project(id, folder.into()).await,
                        _ => Ok(()),
                    };
                }));
                let repo = ["Me/Engine", "me/tool"][pick(2) as usize];
                match does {
                    9 => world.driver(repo).hang(pick(3) == 0),
                    10 => world.driver(repo).break_down(),
                    11 => match pick(3) {
                        0 => world.tools.remove_folder(ENGINE),
                        1 => world.tools.add_checkout(ENGINE, "Me/Engine"),
                        _ => world.engine.hang(pick(4) == 0),
                    },
                    _ => {}
                }
                tokio::time::sleep(Duration::from_millis(pick(4) * pick(900))).await;
            }
            let began = Instant::now();
            host.close().await;
            let took = began.elapsed();
            assert!(took <= 2 * CLOSE_WITHIN, "{seed}: {took:?}");
            assert!(world.home.lock().unwrap().is_some());
            world.engine.hang(false);
            for repo in ["Me/Engine", "me/tool"] {
                world.driver(repo).hang(false);
            }
            tokio::time::sleep(CLOSE_WITHIN).await;
            assert!(!world.engine.had_two_at_once(), "{seed}");
            assert!(world.engine.all_ended(), "{seed}: one works on");
            assert!(asked.iter().all(|act| act.is_finished()), "{seed}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_folders_of_one_repository_at_once_are_one_project() {
        let world = World::new();
        world.tools.add_checkout(r"C:\second", "me/engine");
        world.tools.set_folder_takes(Duration::from_millis(50));
        let host = world.start();
        let (one, other) = tokio::join!(
            host.open_folder(ENGINE.into()),
            host.open_folder(r"C:\second".into())
        );
        assert_eq!(
            (one.unwrap(), other.unwrap()),
            ("me/engine".into(), "me/engine".into())
        );
        settle().await;
        assert_eq!(ids(&host).len(), 1);
        assert_eq!(world.engine.opened().len(), 1);
        assert_eq!(now(&host).projects[0].path, ENGINE);
    }

    #[tokio::test]
    async fn only_transcripts_of_the_project_are_read() {
        let world = World::new();
        let host = world.start();
        host.open_folder(ENGINE.into()).await.unwrap();
        let path = host.transcript("me/engine", 3, "implement-1.jsonl");
        let folder = world.home.project("me/engine").join("transcripts");
        assert_eq!(path, Ok(folder.join("3").join("implement-1.jsonl")));
        assert!(host.transcript("me/engine", 3, r"..\..\x.jsonl").is_err());
        let other = host.transcript("me/other", 3, "implement-1.jsonl");
        assert_eq!(other, Err(closed()));
    }

    #[test]
    fn turns_and_work_of_all_projects_stand_in_one_order() {
        let view = |id: &str, turns: Vec<Turn>, working: Vec<Work>| View {
            project: Shown {
                id: id.into(),
                ..Shown::default()
            },
            turns,
            working,
        };
        let views = vec![
            view(
                "a",
                vec![turn("a1", 30), turn("a2", 10)],
                vec![work("a", 9)],
            ),
            view(
                "b",
                vec![turn("b1", 20), turn("b2", 10)],
                vec![work("b", 3)],
            ),
        ];
        let (projects, turns, working) = merge(views, &Claude::default(), &mut Stands::new(), 100);
        assert_eq!(projects.len(), 2);
        let titles: Vec<_> = turns.iter().map(|turn| turn.title.as_str()).collect();
        assert_eq!(titles, ["a2", "b2", "b1", "a1"], "the longest wait first");
        assert_eq!(working[0].title, "b", "what started first is on top");
    }

    #[test]
    fn a_problem_waits_since_it_began() {
        let project = |id: &str, kinds: &[ProblemKind]| Shown {
            id: id.into(),
            problems: kinds.iter().map(|kind| problem(*kind)).collect(),
            ..Shown::default()
        };
        use ProblemKind::{NoAccess, Offline};
        let mut stands = Stands::new();
        let projects = [
            project("a", &[NoAccess]),
            project("b", &[NoAccess, Offline]),
        ];
        let mut since = |projects: &[Shown], now| -> Vec<(String, u64)> {
            let turns = problem_turns(projects, None, &mut stands, now);
            turns
                .into_iter()
                .map(|turn| (turn.project, turn.since))
                .collect()
        };
        let both = [("a".to_owned(), 1000), ("b".to_owned(), 1000)];
        assert_eq!(since(&projects, 1000), both);
        assert_eq!(since(&projects, 1000 + OFFLINE_PATIENCE - 1), both);
        let offline = [both.to_vec(), vec![("b".to_owned(), 1000)]].concat();
        assert_eq!(since(&projects, 1000 + OFFLINE_PATIENCE), offline);
        assert!(since(&[], 1400).is_empty());
        assert_eq!(since(&projects, 1500)[0].1, 1500, "it came back");
    }

    #[test]
    fn claude_out_of_reach_waits_for_the_owner_after_five_minutes() {
        let projects = ["a", "b"].map(|id| Shown {
            id: id.into(),
            ..Shown::default()
        });
        let mut stands = Stands::new();
        let mut turns = |now| problem_turns(&projects, Some(&claude_offline()), &mut stands, now);
        assert!(turns(1000).is_empty());
        assert!(
            turns(1000 + 299).is_empty(),
            "it often comes back by itself"
        );
        let one = turns(1000 + 300);
        assert_eq!(one.len(), 1, "for all projects together");
        assert_eq!(
            (one[0].since, &one[0].title),
            (1000, &claude_offline().text)
        );
    }

    #[test]
    fn only_what_runs_keeps_the_pc_awake() {
        let mut state = AppState::default();
        assert!(!something_runs(&state));
        state.working.push(work("t", 1));
        assert!(something_runs(&state));
        state.working.clear();
        for (loose, talk, awake) in [
            (true, None, false),
            (true, Some(false), true),
            (true, Some(true), false),
            (false, Some(false), true),
        ] {
            let mut project = Shown::default();
            if loose {
                project.loose.push(row(talk));
            } else {
                project.milestones.push(milestone(row(talk)));
            }
            state.projects = vec![project];
            assert_eq!(something_runs(&state), awake, "{talk:?}");
        }
    }

    fn milestone(own: IssueRow) -> Milestone {
        Milestone {
            title: "M1: t".into(),
            code: None,
            name: "t".into(),
            url: String::new(),
            phase: Phase::Finishing,
            issues: Vec::new(),
            total: 0,
            landed: 0,
            can_run: 0,
            need_decision: 0,
            yours: 0,
            pr: None,
            own: Some(own),
            refused: None,
            actions: Vec::new(),
            history: Vec::new(),
        }
    }

    #[test]
    fn the_end_of_a_usage_limit_is_waited_for() {
        assert_eq!(until_reset(None, 100), None);
        assert_eq!(until_reset(Some(160), 100), Some(Duration::from_secs(61)));
        assert_eq!(until_reset(Some(90), 100), Some(Duration::from_secs(1)));
    }
}
