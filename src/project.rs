//! One open project: its folder, its settings, and the driver that works on it.
//!
//! What stands in the way of the driver is a [`Problem`] of the project and nothing else: it is
//! looked at again until it is gone, and then the driver starts by itself. Neither a driver that
//! does not start nor one that ends in a panic touches another project.
//!
//! The driver is behind two traits: an [`Engine`] opens a [`Driver`] for one repository. Tests
//! use the ones in `fake`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_stream::{Stream, StreamExt};

use crate::folder;
use crate::home::{Home, SavedProject};
use crate::machine::Machine;
use crate::model::{
    Act, ActError, ActErrorKind, Activity, Fix, Problem, ProblemKind, ProjectSettings, Turn, Work,
};
use crate::tools::{Later, Tools};
use crate::worktree;

/// The window gets a project's changes at most this often; the last one always comes.
pub const EVERY: Duration = Duration::from_millis(100);

/// How long the app waits for a driver to end. One that takes longer goes on ending by itself.
pub const CLOSE_WITHIN: Duration = Duration::from_secs(15);

/// What a driver gets to work with.
pub struct Setup {
    /// `owner/name` as the checkout's `origin` spells it.
    pub repo: String,
    /// The main checkout.
    pub checkout: PathBuf,
    /// The repository's folder in the data root, for the run log and the transcripts. It may
    /// not be there yet.
    pub data: PathBuf,
    /// The owner's login on GitHub.
    pub login: String,
    /// `bash.exe` of Git for Windows.
    pub git_bash: PathBuf,
    /// The folder for `--plugin-dir`.
    pub plugin: PathBuf,
    /// Read them when a step starts: they change while the driver runs.
    pub settings: watch::Receiver<ProjectSettings>,
    /// When the owner last looked, for what counts as new to them.
    pub left_at: watch::Receiver<Option<u64>>,
    pub machine: Machine,
}

/// What the window shows of one project, as its driver sees it. The project's `id`, `path` and
/// `settings` and the `project` of turns and work are filled in here, and turns for problems are
/// made from `project.problems`, so a driver can leave all of them out.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    pub project: crate::model::Project,
    pub turns: Vec<Turn>,
    pub working: Vec<Work>,
}

/// The view now and after every change. Who reads late gets the newest and none of those before
/// it. It ends when the driver does. `tokio_stream::wrappers::WatchStream` does all of that.
pub type Views = Pin<Box<dyn Stream<Item = View> + Send>>;

/// Opens the driver of a repository.
pub trait Engine: Send + Sync + 'static {
    /// Goes on with what the run log holds. GitHub being out of reach is no reason to refuse:
    /// the driver shows that as a problem and tries again itself.
    fn open(&self, setup: Setup) -> Later<'_, Result<Arc<dyn Driver>, Problem>>;
}

/// Works on one repository.
pub trait Driver: Send + Sync + 'static {
    /// The stream must not keep the driver alive.
    fn views(&self) -> Views;

    /// Every act but [`Act::Settings`], [`Act::Fix`], [`Act::StopNow`] and
    /// [`Act::OpenWorktree`], which end here.
    fn act(&self, act: Act) -> Later<'_, Result<(), ActError>>;

    /// Whether the owner has the window in front of them.
    fn focused(&self, focused: bool);

    /// Where the worktree of an issue is, or of a milestone's own work by its PR's number.
    fn worktree(&self, issue: u64) -> Option<PathBuf>;

    /// Ends all sessions, as a crash would: the next [`Engine::open`] goes on with them. After
    /// it nothing of the driver writes to GitHub or to the run log.
    fn close(&self) -> Later<'_, ()>;

    /// The same, but the project is paused when it is opened again.
    fn close_paused(&self) -> Later<'_, Result<(), ActError>>;
}

/// What all projects share.
pub struct Shared {
    pub home: Home,
    pub plugin: PathBuf,
    pub machine: Machine,
    pub tools: Arc<dyn Tools>,
    pub engine: Arc<dyn Engine>,
    /// The window is in front of the owner.
    pub looking: watch::Sender<bool>,
    pub left_at: watch::Sender<Option<u64>>,
    /// Something the window shows has changed.
    pub changed: Notify,
    /// The last answer of `gh`, and when it was asked.
    github: tokio::sync::Mutex<Option<(Instant, Result<String, Problem>)>>,
    /// The repositories whose run log is in use, see [`Lease`].
    leases: Mutex<HashSet<String>>,
}

impl Shared {
    pub fn new(
        home: Home,
        plugin: PathBuf,
        machine: Machine,
        tools: Arc<dyn Tools>,
        engine: Arc<dyn Engine>,
        left_at: Option<u64>,
    ) -> Self {
        Self {
            home,
            plugin,
            machine,
            tools,
            engine,
            looking: watch::Sender::new(false),
            left_at: watch::Sender::new(left_at),
            changed: Notify::new(),
            github: tokio::sync::Mutex::default(),
            leases: Mutex::default(),
        }
    }

    fn leases(&self) -> MutexGuard<'_, HashSet<String>> {
        self.leases.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` while another driver has the repository's run log.
    fn lease(self: &Arc<Self>, id: &str) -> Option<Lease> {
        let free = self.leases().insert(id.to_owned());
        free.then(|| Lease {
            shared: Arc::clone(self),
            id: id.to_owned(),
        })
    }

    /// The login `gh` is signed in as. An answer from after `asked` counts for every project, so
    /// `gh` runs once for all that ask together. An older one counts while it is `trusted` and
    /// was no problem.
    async fn login(&self, asked: Instant, trusted: bool) -> Result<String, Problem> {
        let mut last = self.github.lock().await;
        if let Some((at, answer)) = &*last
            && (*at >= asked || trusted && answer.is_ok())
        {
            return answer.clone();
        }
        let at = Instant::now();
        let answer = self.tools.github().await;
        *last = Some((at, answer.clone()));
        answer
    }
}

/// The right to work on a repository's run log. It stays with a driver until that has ended,
/// whatever became of the project meanwhile: two drivers on one run log would do all work twice.
struct Lease {
    shared: Arc<Shared>,
    id: String,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.shared.leases().remove(&self.id);
    }
}

/// A driver that works.
struct Running {
    driver: Arc<dyn Driver>,
    lease: Lease,
}

impl Running {
    /// Ends the driver, and has the project paused the next time if `pause`. Waits no longer than
    /// [`CLOSE_WITHIN`].
    async fn end(self, pause: bool) -> Result<(), ActError> {
        let id = self.lease.id.clone();
        // In tasks of their own: nobody's patience cuts the end short, and a panic is only this
        // project's.
        let ending = tokio::spawn(async move {
            let Self { driver, lease } = self;
            let ended = tokio::spawn(async move {
                if pause {
                    return driver.close_paused().await;
                }
                driver.close().await;
                Ok(())
            });
            ended.await.unwrap_or_else(|panic| {
                tracing::error!(project = lease.id, "its driver broke at its end: {panic}");
                // Nobody knows what of it still runs, so it keeps the run log.
                std::mem::forget(lease);
                Err(does_not_stop())
            })
        });
        match tokio::time::timeout(CLOSE_WITHIN, ending).await {
            Ok(ended) => ended.unwrap_or_else(|_| Err(does_not_stop())),
            Err(_) => {
                tracing::error!(project = id, "its driver does not end");
                Err(does_not_stop())
            }
        }
    }
}

/// An open project.
pub struct Project {
    shared: Arc<Shared>,
    /// `owner/name` in lower case.
    id: String,
    repo: String,
    settings: watch::Sender<ProjectSettings>,
    /// Held while the driver starts or ends, so there is never a second one.
    lifecycle: tokio::sync::Mutex<()>,
    /// Held during [`Project::look`]: a driver that does not answer is not asked again.
    looks: tokio::sync::Mutex<()>,
    /// The project is closed for good.
    closed: watch::Sender<bool>,
    now: Mutex<Now>,
}

/// What changes about a project.
struct Now {
    folder: PathBuf,
    driver: Option<Running>,
    /// Counts the drivers, so a late word of an old one is known as such.
    run: u64,
    /// The last word of the driver. Without one it is empty.
    view: View,
    /// See [`SavedProject::activity`].
    activity: Activity,
    paused_together: bool,
    /// "Resume all" came while there was no driver. The project stays `paused_together` until
    /// one goes on.
    resume_when_open: bool,
    /// What keeps the driver from starting, or what is wrong around it.
    problems: Vec<Problem>,
    /// The driver broke. Only the owner has it start again: it may break after having spent
    /// tokens, and then would do so again and again.
    broken: bool,
}

impl Now {
    fn take_driver(&mut self) -> Option<Running> {
        self.run += 1;
        self.driver.take()
    }
}

impl Project {
    /// The project as it was the last time, or a new one. [`Project::start`] has it work.
    pub fn new(shared: Arc<Shared>, repo: String, saved: SavedProject) -> Arc<Self> {
        Arc::new(Self {
            shared,
            id: repo.to_lowercase(),
            repo,
            settings: watch::Sender::new(saved.settings),
            lifecycle: tokio::sync::Mutex::default(),
            looks: tokio::sync::Mutex::default(),
            closed: watch::Sender::new(false),
            now: Mutex::new(Now {
                folder: saved.folder,
                driver: None,
                run: 0,
                view: View::default(),
                activity: saved.activity,
                paused_together: saved.paused_together,
                resume_when_open: false,
                problems: Vec::new(),
                broken: false,
            }),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn folder(&self) -> PathBuf {
        self.now().folder.clone()
    }

    /// The repository's folder in the data root.
    pub fn data(&self) -> PathBuf {
        self.shared.home.project(&self.repo)
    }

    pub fn saved(&self) -> SavedProject {
        let now = self.now();
        SavedProject {
            folder: now.folder.clone(),
            repo: Some(self.repo.clone()),
            settings: self.settings.borrow().clone(),
            activity: now.activity,
            paused_together: now.paused_together,
        }
    }

    /// What the window shows. Turns for problems are not in it.
    pub fn shown(&self) -> View {
        use crate::model::TurnKind;
        let now = self.now();
        let mut view = now.view.clone();
        let project = &mut view.project;
        project.id.clone_from(&self.id);
        let repo = project.repo.get_or_insert_with(|| self.repo.clone());
        if project.name.is_empty() {
            project.name = repo.rsplit('/').next().unwrap_or_default().to_owned();
        }
        project.path = now.folder.display().to_string();
        project.settings = self.settings.borrow().clone();
        project.activity = now.activity;
        let theirs = std::mem::replace(&mut project.problems, now.problems.clone());
        for problem in theirs {
            if !project.problems.iter().any(|own| own.kind == problem.kind) {
                project.problems.push(problem);
            }
        }
        view.turns.retain(|turn| turn.kind != TurnKind::Problem);
        for turn in &mut view.turns {
            turn.project.clone_from(&self.id);
        }
        for work in &mut view.working {
            work.project.clone_from(&self.id);
        }
        view
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().expect("project lock poisoned")
    }

    fn driver(&self) -> Option<Arc<dyn Driver>> {
        let now = self.now();
        now.driver.as_ref().map(|one| Arc::clone(&one.driver))
    }

    fn changed(&self) {
        self.shared.changed.notify_one();
    }

    /// Starts the driver if nothing stands in its way. `gh` need not have been asked again since
    /// `asked`.
    pub async fn start(self: &Arc<Self>, asked: Instant) {
        let _one = self.lifecycle.lock().await;
        self.open_driver(asked).await;
    }

    /// Needs the lifecycle lock.
    async fn open_driver(self: &Arc<Self>, asked: Instant) {
        let mut closed = self.closed.subscribe();
        if *closed.borrow() || self.driver().is_some() {
            return;
        }
        let Some(lease) = self.shared.lease(&self.id) else {
            return self.stuck(still_ends());
        };
        let setup = tokio::select! {
            setup = self.setup(asked) => setup,
            // `gh` may hang, and closing does not wait for it.
            _ = closed.wait_for(|closed| *closed) => return,
        };
        let opened = match setup {
            Ok((setup, place)) => {
                let engine = Arc::clone(&self.shared.engine);
                // In a task of its own, so that a panic is only this project's.
                let opening = tokio::spawn(async move {
                    let driver = engine.open(setup).await?;
                    Ok(Running { driver, lease })
                });
                match opening.await {
                    Ok(opened) => opened.map(|running| (running, place)),
                    Err(panic) => {
                        tracing::error!(project = self.repo, "the driver did not start: {panic}");
                        self.now().broken = true;
                        Err(broke())
                    }
                }
            }
            Err(problem) => Err(problem),
        };
        let (running, place) = match opened {
            Ok(opened) => opened,
            Err(problem) => return self.stuck(problem),
        };
        if *closed.borrow() {
            // Whoever closed the project may not have waited for this one.
            let _ = running.end(false).await;
            return;
        }
        let driver = Arc::clone(&running.driver);
        let (run, paused, resume) = {
            let mut now = self.now();
            now.run += 1;
            now.driver = Some(running);
            now.problems = place.into_iter().collect();
            let resume = std::mem::take(&mut now.resume_when_open);
            now.paused_together &= !resume;
            (now.run, now.paused_together, resume)
        };
        // Read after the driver can be seen: a change from now on reaches it, too.
        driver.focused(*self.shared.looking.borrow());
        if paused && let Err(error) = carry_out(&driver, Act::PauseProject).await {
            tracing::warn!(project = self.repo, "it is not paused: {}", error.text);
        }
        if resume && let Err(error) = carry_out(&driver, Act::ResumeProject).await {
            tracing::warn!(project = self.repo, "it does not go on: {}", error.text);
            self.now().paused_together = true;
        }
        tracing::info!(project = self.repo, "opened");
        let project = Arc::clone(self);
        let following = tokio::spawn(Arc::clone(self).follow(driver.views(), run));
        tokio::spawn(async move {
            if let Err(panic) = following.await {
                tracing::error!(project = project.repo, "cannot show it: {panic}");
            }
            project.ended(run).await;
        });
        self.changed();
    }

    /// Everything the driver needs, and what is wrong with the place but does not keep it from
    /// starting; or what does.
    async fn setup(&self, asked: Instant) -> Result<(Setup, Option<Problem>), Problem> {
        let shared = &self.shared;
        let folder = self.folder();
        let found = shared.tools.folder(&folder).await;
        let repo = found.repo?;
        if !repo.eq_ignore_ascii_case(&self.repo) {
            return Err(folder::of_another(&folder, &repo, &self.repo));
        }
        let login = shared.login(asked, true).await?;
        let git_bash = shared.tools.git_bash()?;
        // A full drive only keeps new issues from starting. The driver looks at that itself, and
        // merging what is ready is what frees the drive.
        let place = shared.tools.place(&found.path).await;
        let setup = Setup {
            repo,
            checkout: found.path,
            data: self.data(),
            login,
            git_bash,
            plugin: shared.plugin.clone(),
            settings: self.settings.subscribe(),
            left_at: shared.left_at.subscribe(),
            machine: shared.machine.clone(),
        };
        Ok((setup, place))
    }

    /// There is no driver, and this is why.
    fn stuck(&self, problem: Problem) {
        {
            let mut now = self.now();
            now.view = View::default();
            if now.problems.as_slice() == [problem.clone()] {
                return;
            }
            tracing::warn!(project = self.repo, "it cannot work: {}", problem.text);
            now.problems = vec![problem];
        }
        self.changed();
    }

    /// Takes over what driver number `run` says, until it says nothing any more.
    async fn follow(self: Arc<Self>, mut views: Views, run: u64) {
        while let Some(view) = views.next().await {
            {
                let mut now = self.now();
                if now.run != run {
                    return;
                }
                let was = std::mem::replace(&mut now.activity, view.project.activity);
                let rests = |activity| matches!(activity, Activity::Pausing | Activity::Paused);
                // The owner let it go on by hand, so a later pause is not that of all projects.
                if rests(was) && !rests(now.activity) {
                    now.paused_together = false;
                }
                now.view = view;
            }
            self.changed();
            tokio::time::sleep(EVERY).await;
        }
    }

    /// Driver number `run` ended. If nobody closed it, it broke.
    async fn ended(self: Arc<Self>, run: u64) {
        let _one = self.lifecycle.lock().await;
        let driver = {
            let mut now = self.now();
            if now.run != run {
                return;
            }
            now.broken = true;
            now.take_driver()
        };
        tracing::error!(project = self.repo, "the driver ended by itself");
        self.stuck(broke());
        if let Some(driver) = driver {
            let _ = driver.end(false).await;
        }
    }

    /// Looks at the project again, which happens all the time: whether what kept the driver from
    /// starting is gone, and whether the place of one that runs is still there.
    pub async fn look(self: &Arc<Self>, asked: Instant) {
        let Ok(_one) = self.looks.try_lock() else {
            return;
        };
        let Some(driver) = self.driver() else {
            // Whoever has the lock starts or ends it right now.
            if let Ok(_one) = self.lifecycle.try_lock()
                && !self.now().broken
            {
                self.open_driver(asked).await;
            }
            return;
        };
        self.look_at_place().await;
        // The driver reads its token again only when it has something to ask.
        if self.has_problem(ProblemKind::GhSignedOut)
            && self.shared.login(asked, false).await.is_ok()
        {
            let _ = carry_out(&driver, Act::Refresh).await;
        }
    }

    async fn look_at_place(&self) {
        let place = self.shared.tools.place(&self.folder()).await;
        let changed = {
            let mut now = self.now();
            let problems: Vec<Problem> = place.into_iter().collect();
            let changed = now.driver.is_some() && now.problems != problems;
            if changed {
                now.problems = problems;
            }
            changed
        };
        if changed {
            self.changed();
        }
    }

    fn has_problem(&self, kind: ProblemKind) -> bool {
        let now = self.now();
        let mut all = now.problems.iter().chain(&now.view.project.problems);
        all.any(|problem| problem.kind == kind)
    }

    /// The owner says that it should work now.
    pub async fn retry(self: &Arc<Self>) -> Result<(), ActError> {
        self.now().broken = false;
        if self.driver().is_none() {
            self.start(Instant::now()).await;
            return Ok(());
        }
        self.look_at_place().await;
        self.act(Act::Refresh).await
    }

    /// Has the driver carry out an act.
    pub async fn act(&self, act: Act) -> Result<(), ActError> {
        let driver = self.driver().ok_or_else(|| self.why_not())?;
        let by_hand = matches!(act, Act::PauseProject | Act::ResumeProject);
        carry_out(&driver, act).await?;
        if by_hand {
            self.now().paused_together = false;
            self.changed();
        }
        Ok(())
    }

    /// Why there is no driver to carry out an act.
    fn why_not(&self) -> ActError {
        if *self.closed.borrow() {
            return closed();
        }
        rejected(match self.now().problems.first() {
            Some(problem) => problem.text.clone(),
            None => "The project is still being opened. Try again in a moment.".to_owned(),
        })
    }

    /// Ends the sessions and leaves the project paused.
    pub async fn stop_now(self: &Arc<Self>) -> Result<(), ActError> {
        let _one = self.lifecycle.lock().await;
        let driver = self.now().take_driver();
        let driver = driver.ok_or_else(|| self.why_not())?;
        if let Err(error) = driver.end(true).await {
            // It would go on with everything if it was opened now.
            self.now().broken = true;
            self.stuck(storage(error.text.clone()));
            return Err(error);
        }
        {
            let mut now = self.now();
            now.activity = Activity::Paused;
            now.paused_together = false;
            now.view.working.clear();
        }
        self.changed();
        self.open_driver(Instant::now()).await;
        Ok(())
    }

    /// The checkout is somewhere else now.
    pub async fn move_to(self: &Arc<Self>, folder: PathBuf) {
        let _one = self.lifecycle.lock().await;
        let old = self.folder();
        let driver = {
            let mut now = self.now();
            now.folder.clone_from(&folder);
            now.broken = false;
            now.problems.clear();
            now.take_driver()
        };
        self.changed();
        if let Some(driver) = driver {
            // It works in the old one.
            let _ = driver.end(false).await;
        }
        // An issue whose worktree stayed behind says so when it goes on.
        if let Err(error) = worktree::follow(&old, &folder).await {
            tracing::warn!(project = self.repo, "its worktrees stay behind: {error:#}");
        }
        self.open_driver(Instant::now()).await;
    }

    pub fn settings(&self) -> ProjectSettings {
        self.settings.borrow().clone()
    }

    /// They count from the next step on: the driver reads them when one starts.
    pub fn set_settings(&self, settings: ProjectSettings) {
        self.settings.send_replace(settings);
        self.changed();
    }

    /// Pauses the project if it works, and remembers that it was not the owner's own doing.
    pub async fn pause_together(&self) -> Result<(), ActError> {
        let driver = {
            let mut now = self.now();
            if now.activity != Activity::Working {
                return Ok(());
            }
            // Before the driver is looked for: one that starts now sees it.
            now.paused_together = true;
            now.resume_when_open = false;
            if now.driver.is_none() {
                now.activity = Activity::Paused;
            }
            now.driver.as_ref().map(|one| Arc::clone(&one.driver))
        };
        self.changed();
        if let Some(driver) = driver
            && let Err(error) = carry_out(&driver, Act::PauseProject).await
        {
            self.now().paused_together = false;
            return Err(error);
        }
        Ok(())
    }

    /// Lets the project go on if [`Project::pause_together`] paused it, and says whether it did.
    pub async fn resume_together(&self) -> Result<bool, ActError> {
        let driver = {
            let mut now = self.now();
            if !now.paused_together {
                return Ok(false);
            }
            if now.driver.is_none() {
                // Its run log is still paused. The driver that opens takes the wish.
                now.resume_when_open = true;
                now.activity = Activity::Working;
            } else {
                now.paused_together = false;
            }
            now.driver.as_ref().map(|one| Arc::clone(&one.driver))
        };
        self.changed();
        if let Some(driver) = driver
            && let Err(error) = carry_out(&driver, Act::ResumeProject).await
        {
            self.now().paused_together = true;
            return Err(error);
        }
        Ok(true)
    }

    pub fn focused(&self, focused: bool) {
        if let Some(driver) = self.driver() {
            driver.focused(focused);
        }
    }

    /// Where an issue's worktree is.
    pub fn worktree(&self, issue: u64) -> Result<PathBuf, ActError> {
        let driver = self.driver().ok_or_else(|| self.why_not())?;
        let worktree = driver.worktree(issue);
        worktree.ok_or_else(|| rejected(format!("#{issue} has no folder of its own now.")))
    }

    /// Ends the driver, and no other starts. One that is just starting or does not end within
    /// [`CLOSE_WITHIN`] ends by itself later.
    pub async fn close(&self) {
        self.closed.send_replace(true);
        let ending = async {
            let _one = self.lifecycle.lock().await;
            let driver = self.now().take_driver();
            if let Some(driver) = driver {
                let _ = driver.end(false).await;
            }
        };
        if tokio::time::timeout(CLOSE_WITHIN, ending).await.is_err() {
            tracing::error!(project = self.repo, "not closed in time");
        }
    }
}

/// In a task of its own: a panic must not leave the window waiting for an answer, and an act that
/// has begun is finished also when nobody waits for it.
async fn carry_out(driver: &Arc<dyn Driver>, act: Act) -> Result<(), ActError> {
    let driver = Arc::clone(driver);
    let done = tokio::spawn(async move { driver.act(act).await }).await;
    done.unwrap_or_else(|panic| {
        tracing::error!("an act broke: {panic}");
        Err(rejected(
            "Something is wrong in afterhours. Its log says more.",
        ))
    })
}

pub fn rejected(text: impl Into<String>) -> ActError {
    ActError {
        kind: ActErrorKind::Rejected,
        text: text.into(),
    }
}

pub fn closed() -> ActError {
    ActError {
        kind: ActErrorKind::Closed,
        text: "This project is not open any more.".to_owned(),
    }
}

fn storage(text: String) -> Problem {
    Problem {
        kind: ProblemKind::Storage,
        text,
        fix: Some(Fix::Retry),
    }
}

fn does_not_stop() -> ActError {
    ActError {
        kind: ActErrorKind::Storage,
        text: "The project does not stop. Quit afterhours to end it.".to_owned(),
    }
}

/// For a repository whose last driver has its run log.
fn still_ends() -> Problem {
    storage("What ran here before has not ended yet. Quit afterhours if this stays.".to_owned())
}

/// For a driver that ended in a panic.
fn broke() -> Problem {
    storage("Something went wrong in afterhours, so this project stands still.".to_owned())
}

/// The prompt goes to `claude` with the issue's number in it.
pub fn check_settings(settings: ProjectSettings) -> Result<ProjectSettings, ActError> {
    let set = |text: Option<String>| {
        let text = text.map(|text| text.trim().to_owned());
        text.filter(|text| !text.is_empty())
    };
    let patterns = |all: Vec<String>| all.into_iter().filter_map(|one| set(Some(one))).collect();
    let settings = ProjectSettings {
        prepare: set(settings.prepare),
        implement: set(settings.implement),
        gate: set(settings.gate),
        checks: patterns(settings.checks),
        tests: patterns(settings.tests),
    };
    match &settings.implement {
        Some(prompt) if !prompt.contains("{issue}") => {
            Err(rejected("The prompt needs {issue} where the number goes."))
        }
        _ => Ok(settings),
    }
}

/// Drivers in memory, for tests.
#[cfg(test)]
pub mod fake {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio_stream::wrappers::WatchStream;

    use super::*;

    /// The run logs outlive the drivers, as the real ones do.
    type Logs = Arc<Mutex<HashMap<String, View>>>;

    #[derive(Default)]
    pub struct FakeEngine {
        logs: Logs,
        drivers: Mutex<Vec<Arc<FakeDriver>>>,
        refuses: Mutex<HashMap<String, Problem>>,
        panics_for: Mutex<Option<String>>,
        /// Opening a driver waits while this is on.
        slow: watch::Sender<bool>,
        /// A driver came while the one before it had not ended.
        twice: AtomicBool,
    }

    impl FakeEngine {
        /// What the run log of `repo` holds before its driver starts.
        pub fn set_log(&self, repo: &str, change: impl FnOnce(&mut View)) {
            change(
                self.logs
                    .lock()
                    .unwrap()
                    .entry(repo.to_owned())
                    .or_default(),
            );
        }

        pub fn refuse(&self, repo: &str, problem: Problem) {
            self.refuses.lock().unwrap().insert(repo.into(), problem);
        }

        pub fn refuse_no_more(&self) {
            self.refuses.lock().unwrap().clear();
        }

        pub fn panic_for(&self, repo: Option<&str>) {
            *self.panics_for.lock().unwrap() = repo.map(str::to_owned);
        }

        /// Whether opening a driver hangs from now on.
        pub fn hang(&self, on: bool) {
            self.slow.send_replace(on);
        }

        pub fn had_two_at_once(&self) -> bool {
            self.twice.load(Ordering::SeqCst)
        }

        pub fn all_ended(&self) -> bool {
            let drivers = self.drivers.lock().unwrap();
            drivers.iter().all(|one| one.ended.load(Ordering::SeqCst))
        }

        /// The repositories whose drivers were opened, in order.
        pub fn opened(&self) -> Vec<String> {
            let drivers = self.drivers.lock().unwrap();
            drivers.iter().map(|one| one.setup.repo.clone()).collect()
        }

        /// The newest driver of `repo`.
        pub fn driver(&self, repo: &str) -> Arc<FakeDriver> {
            let drivers = self.drivers.lock().unwrap();
            let newest = drivers.iter().rfind(|driver| driver.setup.repo == repo);
            Arc::clone(newest.unwrap_or_else(|| panic!("{repo} has no driver")))
        }
    }

    impl Engine for FakeEngine {
        fn open(&self, setup: Setup) -> Later<'_, Result<Arc<dyn Driver>, Problem>> {
            Box::pin(async move {
                let panics = self.panics_for.lock().unwrap().as_ref() == Some(&setup.repo);
                assert!(!panics, "the run log is upside down");
                if let Some(problem) = self.refuses.lock().unwrap().get(&setup.repo) {
                    return Err(problem.clone());
                }
                let _ = self.slow.subscribe().wait_for(|slow| !slow).await;
                for other in self.drivers.lock().unwrap().iter() {
                    let same = other.setup.repo.eq_ignore_ascii_case(&setup.repo);
                    if same && !other.ended.load(Ordering::SeqCst) {
                        self.twice.store(true, Ordering::SeqCst);
                    }
                }
                let view = self.logs.lock().unwrap().get(&setup.repo).cloned();
                let driver = Arc::new(FakeDriver {
                    logs: Arc::clone(&self.logs),
                    view: Mutex::new(Some(watch::Sender::new(view.unwrap_or_default()))),
                    setup,
                    acts: Mutex::default(),
                    answer: Mutex::new(Ok(())),
                    focused: Mutex::default(),
                    hangs: watch::Sender::new(false),
                    panics_at_its_end: AtomicBool::new(false),
                    ended: AtomicBool::new(false),
                });
                self.drivers.lock().unwrap().push(Arc::clone(&driver));
                Ok(driver as Arc<dyn Driver>)
            })
        }
    }

    pub struct FakeDriver {
        pub setup: Setup,
        logs: Logs,
        /// `None` once it ended.
        view: Mutex<Option<watch::Sender<View>>>,
        acts: Mutex<Vec<Act>>,
        answer: Mutex<Result<(), ActError>>,
        focused: Mutex<Vec<bool>>,
        hangs: watch::Sender<bool>,
        panics_at_its_end: AtomicBool,
        /// It was closed, and nothing of it runs any more.
        ended: AtomicBool,
    }

    impl FakeDriver {
        pub fn say(&self, change: impl FnOnce(&mut View)) {
            if let Some(view) = &*self.view.lock().unwrap() {
                view.send_modify(change);
                let now = view.borrow().clone();
                self.logs
                    .lock()
                    .unwrap()
                    .insert(self.setup.repo.clone(), now);
            }
        }

        /// Its task ends without being asked to.
        pub fn break_down(&self) {
            self.view.lock().unwrap().take();
        }

        pub fn is_closed(&self) -> bool {
            self.view.lock().unwrap().is_none()
        }

        /// Whether it hangs from now on: then it answers no act and does not end.
        pub fn hang(&self, on: bool) {
            self.hangs.send_replace(on);
        }

        async fn until_it_moves(&self) {
            let _ = self.hangs.subscribe().wait_for(|hangs| !hangs).await;
        }

        pub fn panic_at_its_end(&self) {
            self.panics_at_its_end.store(true, Ordering::SeqCst);
        }

        pub fn acts(&self) -> Vec<Act> {
            self.acts.lock().unwrap().clone()
        }

        /// What it answers to every act from now on.
        pub fn set_answer(&self, answer: Result<(), ActError>) {
            *self.answer.lock().unwrap() = answer;
        }

        pub fn told_of_focus(&self) -> Vec<bool> {
            self.focused.lock().unwrap().clone()
        }
    }

    impl Driver for FakeDriver {
        fn views(&self) -> Views {
            let view = self.view.lock().unwrap();
            Box::pin(WatchStream::new(view.as_ref().unwrap().subscribe()))
        }

        fn act(&self, act: Act) -> Later<'_, Result<(), ActError>> {
            Box::pin(async move {
                assert_ne!(act, Act::Take { issue: 0 }, "an act that breaks");
                self.acts.lock().unwrap().push(act.clone());
                self.until_it_moves().await;
                self.answer.lock().unwrap().clone()?;
                let activity = match act {
                    Act::PauseProject => Activity::Paused,
                    Act::ResumeProject | Act::Run { .. } => Activity::Working,
                    _ => return Ok(()),
                };
                self.say(|view| view.project.activity = activity);
                Ok(())
            })
        }

        fn focused(&self, focused: bool) {
            self.focused.lock().unwrap().push(focused);
        }

        fn worktree(&self, issue: u64) -> Option<PathBuf> {
            (issue < 100).then(|| self.setup.checkout.join(issue.to_string()))
        }

        fn close(&self) -> Later<'_, ()> {
            Box::pin(async {
                let panics = self.panics_at_its_end.load(Ordering::SeqCst);
                assert!(!panics, "a lock is poisoned");
                self.until_it_moves().await;
                // Ending takes a moment.
                tokio::time::sleep(Duration::from_secs(1)).await;
                self.view.lock().unwrap().take();
                self.ended.store(true, Ordering::SeqCst);
            })
        }

        fn close_paused(&self) -> Later<'_, Result<(), ActError>> {
            Box::pin(async {
                self.close().await;
                let mut logs = self.logs.lock().unwrap();
                let log = logs.entry(self.setup.repo.clone()).or_default();
                log.project.activity = Activity::Paused;
                self.answer.lock().unwrap().clone()
            })
        }
    }
}
