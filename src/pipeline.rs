//! The driver of one project: a task that owns the state ([`DriverState`]) and writes the run
//! log, a poller that reads GitHub, and a worker that starts one task per running issue.
//!
//! - [`start`] loads the run log and starts them. The [`Handle`] is the way in: the owner's
//!   orders, the state, and [`Handle::close`].
//! - `worker` decides between issues: what goes on after a restart, what lands, whether a
//!   round's own work is due and which issue is next.
//! - `run` takes one issue, or a round's own work, through its steps.
//! - The rules are pure functions elsewhere: [`crate::state`], [`crate::picker`],
//!   [`crate::landing`] and `job`.
//!
//! Everything that is decided about GitHub is decided on a state that one read brought up to
//! date ([`Sight::look`]). A change is in the run log before anyone sees it.

mod handle;
mod job;
mod prompts;
mod run;
mod worker;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task;
use tokio::time::Instant;
use tracing::Instrument;

pub use handle::Handle;
pub use prompts::{DEFAULT_IMPLEMENT, ISSUE_PLACEHOLDER};

use crate::changes::Watched;
use crate::clock::now_unix;
use crate::github::{self, Github, MergeMethod};
use crate::machine::Machine;
use crate::model::{ActError, ActErrorKind, ProjectSettings, Step};
use crate::picker::Busy;
use crate::runner::{Inbox, KillSwitch, Runner, Said};
use crate::state::{
    self, DriverState, Ending, Entry, Event, FAILED_BEFORE_RESTART, Found, ItemKind, Kept, Order,
    Read, ReadError, apply, apply_event, apply_read, log_event,
};
use crate::store::{NewStep, Outcome, StepRecord, Store};
use crate::worktree::Workspace;
use job::to_resume;
use worker::Worker;

/// How the driver works: who the owner is, how often it reads GitHub, how long a step may
/// run and where sessions find their skills and write their transcripts.
#[derive(Debug, Clone)]
pub struct DriverConfig {
    /// `owner/name`, for the log: several projects share it.
    pub project: String,
    /// The owner's GitHub login.
    pub owner: String,
    /// Time between two reads of GitHub while the owner looks or an issue waits for CI.
    pub interval: Duration,
    /// The same while neither is so.
    pub slow_interval: Duration,
    /// The same while the project has nothing on.
    pub idle_interval: Duration,
    /// The hard timeout of one session.
    pub step_timeout: Duration,
    /// The plugin every session loads with `--plugin-dir`.
    pub plugin_dir: PathBuf,
    /// The project's data; transcripts go to its `transcripts/`.
    pub data_dir: PathBuf,
    /// How long a PR may show no checks at all before the driver takes it that the project
    /// runs none on such PRs, and how long an update-branch may take to show a new head.
    pub no_checks_grace: Duration,
    /// How long git may take to say what the commits of a round changed. Landings and starts wait
    /// meanwhile; after it the round's PR is written with what is known.
    pub changes_within: Duration,
    /// How long a session waits before it starts again after `claude` could not work. While
    /// that lasts, the waits get longer.
    pub claude_again: Duration,
    /// They may change while the driver runs. What a change says counts from the next step on.
    pub settings: watch::Receiver<ProjectSettings>,
}

impl DriverConfig {
    /// Whatever is logged inside it names the project.
    fn span(&self) -> tracing::Span {
        tracing::info_span!("project", name = %self.project)
    }
}

/// An order with the driver task's answer.
type Request = (Order, oneshot::Sender<Result<(), ActError>>);
/// An event with the driver task's answer once the state shows it.
type Report = (Event, oneshot::Sender<()>);
/// A read of GitHub; the answer is whether the state took it.
type Reading = (Read, oneshot::Sender<bool>);
/// What an issue's session does now.
type Nowadays = (u64, Option<String>);
/// `None` once the project is closed: whoever comes too late writes nothing.
type SharedStore = Arc<Mutex<Option<Store>>>;

/// Whether GitHub is away or no longer takes the owner's sign-in. The same works once that is
/// over, so whoever runs into it waits: it is never an issue's failure.
fn is_away(error: &anyhow::Error) -> bool {
    github::is_offline(error) || state::is_signed_out(&format!("{error:#}"))
}

/// Runs `work` on the store off the async runtime.
async fn with_store<T: Send + 'static>(
    store: &SharedStore,
    work: impl FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let store = Arc::clone(store);
    let done = task::spawn_blocking(move || {
        let mut store = store.lock().expect("run log lock poisoned");
        let open = store
            .as_mut()
            .ok_or_else(|| anyhow!("the project is closed"))?;
        work(open)
    });
    done.await
        .map_err(|error| anyhow!("the run log failed: {error}"))?
}

/// Where the driver task finds the switches an order has to pull.
#[derive(Default)]
struct Kills {
    /// Ends the worker's pass between issues before its next write.
    pass: Option<KillSwitch>,
    /// By issue: ends its run.
    issues: HashMap<u64, KillSwitch>,
    /// By issue: ends the session that answers the owner.
    talks: HashMap<u64, KillSwitch>,
}

impl Kills {
    /// Pulls the switches an accepted order asks for.
    fn obey(&mut self, order: &Order) {
        match order {
            Order::Stop { issue } => {
                let switches = [self.issues.remove(issue), self.talks.remove(issue)];
                switches.iter().flatten().for_each(KillSwitch::kill);
            }
            // The pass may be about to land a PR of the milestone.
            Order::Pause | Order::SwitchOff { .. } => {
                if let Some(switch) = self.pass.take() {
                    switch.kill();
                }
            }
            _ => {}
        }
    }
}

/// What the parts of the driver tell each other beside the state.
struct Shared {
    /// Wakes the poller for a read right away.
    refresh: Notify,
    /// The owner looks at the project now.
    focused: watch::Sender<bool>,
    /// Counts the times the driver changed GitHub. A read that began before the newest
    /// change is out of date and dropped.
    epoch: AtomicU64,
    /// The changes that the snapshot in the state has: [`Shared::epoch`] when it was read.
    shown: AtomicU64,
    /// Counts the poller's reads, also those that failed.
    polls: watch::Sender<u64>,
    /// The issues the worker is on, by number, until all it does about their end is done:
    /// after a Stop that is later than the state says. Those the owner talks to too.
    busy: watch::Sender<BTreeMap<u64, Busy>>,
    /// The issues whose landing the worker tries again at the same head: the owner dealt with
    /// what GitHub refused, or GitHub could not decide.
    retry: Mutex<HashSet<u64>>,
    /// The issues the owner is handing back right now. The worker takes none of them before
    /// GitHub and the run log have all of it.
    handing_back: Mutex<HashSet<u64>>,
    /// The words whose hand-back failed, by issue: their ids in the run log. The issue may
    /// have gone back all the same; else the owner's next hand-back replaces them.
    unsent: Mutex<HashMap<u64, i64>>,
    /// The ways to the sessions that run now, by issue.
    lines: Mutex<HashMap<u64, Listener>>,
    kills: Mutex<Kills>,
    /// Held from the read that decides on a merge until the merge, and while a round begins or
    /// ends: another merge in between would put this one behind without anyone noticing.
    merging: tokio::sync::Mutex<()>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            refresh: Notify::new(),
            focused: watch::channel(false).0,
            epoch: AtomicU64::new(0),
            // Nothing is read yet.
            shown: AtomicU64::new(u64::MAX),
            polls: watch::channel(0).0,
            busy: watch::channel(BTreeMap::new()).0,
            retry: Mutex::default(),
            handing_back: Mutex::default(),
            unsent: Mutex::default(),
            lines: Mutex::default(),
            kills: Mutex::default(),
            merging: tokio::sync::Mutex::default(),
        }
    }
}

/// A session that takes the owner's messages.
struct Listener {
    inbox: Inbox,
    /// Stands before every message.
    intro: &'static str,
    /// The row of its step, for one that works on its issue.
    row: Option<i64>,
}

/// A session takes the owner's messages until this is dropped.
struct Line<'a> {
    shared: &'a Shared,
    issue: u64,
}

impl Drop for Line<'_> {
    fn drop(&mut self) {
        let mut lines = self.shared.lines.lock().expect("lock poisoned");
        lines.remove(&self.issue);
    }
}

/// The owner talks to the issue's session: the worker stays off it until this is dropped.
struct Talking {
    shared: Arc<Shared>,
    issue: u64,
}

impl Drop for Talking {
    fn drop(&mut self) {
        self.shared.leave(self.issue);
    }
}

/// Keeps the worker off an issue until it is dropped.
struct HandingBack {
    shared: Arc<Shared>,
    issue: u64,
}

impl Drop for HandingBack {
    fn drop(&mut self) {
        let mut handing_back = self.shared.handing_back.lock().expect("lock poisoned");
        handing_back.remove(&self.issue);
    }
}

impl Shared {
    /// GitHub changed: reads under way no longer count, and a new one starts now.
    fn outdated(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.refresh.notify_one();
    }

    /// Whether the state does not show all that the driver did to GitHub.
    fn is_outdated(&self) -> bool {
        self.shown.load(Ordering::SeqCst) != self.epoch.load(Ordering::SeqCst)
    }

    /// Notes that the worker takes this issue, or the owner's talk does. `false` while the
    /// owner hands it back or talks to its session, or the worker is on it.
    fn take(&self, issue: Busy) -> bool {
        let handing_back = self.handing_back.lock().expect("lock poisoned");
        let free = !handing_back.contains(&issue.number)
            && !self.busy.borrow().contains_key(&issue.number);
        if free {
            self.busy.send_modify(|on| {
                on.insert(issue.number, issue);
            });
        }
        free
    }

    fn leave(&self, issue: u64) {
        self.busy.send_modify(|on| {
            on.remove(&issue);
        });
    }

    /// Keeps the worker off `issue`. `None` when it is on it, or when another hand-back is
    /// under way.
    fn hold_back(self: &Arc<Self>, issue: u64) -> Option<HandingBack> {
        let mut handing_back = self.handing_back.lock().expect("lock poisoned");
        let free = !self.busy.borrow().contains_key(&issue) && handing_back.insert(issue);
        free.then(|| HandingBack {
            shared: Arc::clone(self),
            issue,
        })
    }

    /// Lets the owner write to the issue's session.
    fn listen(&self, issue: u64, listener: Listener) -> Line<'_> {
        let mut lines = self.lines.lock().expect("lock poisoned");
        lines.insert(issue, listener);
        Line {
            shared: self,
            issue,
        }
    }

    /// The step row of the session that works on `issue` and takes messages.
    fn row_of(&self, issue: u64) -> Option<i64> {
        let lines = self.lines.lock().expect("lock poisoned");
        lines.get(&issue)?.row
    }

    /// Gives the owner's words to the session that runs for `issue`, if one takes them.
    fn tell(&self, issue: u64, words: &str) -> bool {
        let lines = self.lines.lock().expect("lock poisoned");
        lines.get(&issue).is_some_and(|to| {
            to.inbox.send(Said {
                words: words.to_owned(),
                prompt: format!("{}\n\n{words}", to.intro),
            })
        })
    }

    /// The issues the worker is on, and those whose sessions the owner talks to.
    fn busy(&self) -> Vec<Busy> {
        self.busy.borrow().values().cloned().collect()
    }

    fn kills(&self) -> std::sync::MutexGuard<'_, Kills> {
        self.kills.lock().expect("lock poisoned")
    }
}

/// How everyone here sees GitHub: through one reader, and with the state brought up to it.
struct Sight<G> {
    github: Arc<G>,
    /// Those who ask at the same time share a read.
    reader: github::Reader<G>,
    store: SharedStore,
    shared: Arc<Shared>,
    state: watch::Receiver<DriverState>,
    readings: mpsc::Sender<Reading>,
}

impl<G: Github> Sight<G> {
    /// The state, brought up to GitHub as it is from now on. An error is in the state too, as
    /// [`DriverState::read_error`].
    async fn look(&self) -> anyhow::Result<DriverState> {
        loop {
            let epoch = self.shared.epoch.load(Ordering::SeqCst);
            let found = self.read().await;
            let failed = found.as_ref().err().map(|error| Read {
                result: Err(ReadError {
                    text: format!("{error:#}"),
                    offline: github::is_offline(error),
                }),
                epoch,
            });
            let (read, error) = match (found, failed) {
                (Ok(found), _) => {
                    let result = Ok(found);
                    (Read { result, epoch }, None)
                }
                (Err(error), read) => (read.expect("an error has its read"), Some(error)),
            };
            let (reply, took) = oneshot::channel();
            let gone = || anyhow!("the project is closed");
            self.readings
                .send((read, reply))
                .await
                .map_err(|_| gone())?;
            let took = took.await.map_err(|_| gone())?;
            if let Some(error) = error {
                return Err(error);
            }
            // Otherwise the driver changed GitHub meanwhile: this read may not show it.
            if took {
                return Ok(self.state.borrow().clone());
            }
        }
    }

    async fn read(&self) -> anyhow::Result<Found> {
        // The state is never ahead of the run log, so no round is missing here for long.
        let asked: BTreeSet<String> = {
            let state = self.state.borrow();
            let rounds = state.kept.rounds.iter().filter(|round| !round.tidied);
            // Never the default branch: every PR that ever merged into it would come along.
            rounds.map(|round| round.branch.clone()).collect()
        };
        let branches: Vec<String> = asked.iter().cloned().collect();
        let snapshot = self.reader.read(&branches).await?;
        // After the read: the branch of every PR in it is in the run log by now.
        let rounds = asked.clone();
        let log = move |store: &mut Store| Ok((store.all_steps()?, store.commits(&rounds)?));
        let (steps, commits) = with_store(&self.store, log).await?;
        Ok(Found {
            snapshot: Arc::unwrap_or_clone(snapshot),
            asked,
            steps: Arc::new(steps),
            commits: Arc::new(commits),
        })
    }

    /// The state, when it shows all that the driver did to GitHub; else GitHub is read first.
    async fn current(&self) -> anyhow::Result<DriverState> {
        match self.shared.is_outdated() {
            true => self.look().await,
            false => Ok(self.state.borrow().clone()),
        }
    }

    /// How a PR merges into `branch`: with the first of the repository's methods that the rules
    /// of the branch take too. GitHub would refuse any other for good.
    async fn method(&self, methods: &[MergeMethod], branch: &str) -> MergeMethod {
        let first = methods.first().copied().unwrap_or_default();
        if methods.len() < 2 {
            return first;
        }
        match self.github.branch_methods(branch).await {
            Ok(allowed) => {
                let mut methods = methods.iter().copied();
                methods.find(|on| allowed.contains(on)).unwrap_or(first)
            }
            Err(error) => {
                tracing::warn!(%branch, "goes by the repository's settings: {error:#}");
                first
            }
        }
    }

    /// The branch no session may push to. Before the first read nobody knows its name; most
    /// call it `main`.
    fn default_branch(&self) -> String {
        default_branch(&self.state.borrow())
    }
}

fn default_branch(state: &DriverState) -> String {
    let known = state.snapshot.as_ref();
    known.map_or_else(
        || "main".to_owned(),
        |read| read.repo.default_branch.clone(),
    )
}

/// An issue whose run had ended when afterhours did, but not all that follows from it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unended {
    issue: u64,
    entry: Entry,
    /// How it ended, when the owner does not know yet.
    ending: Option<Ending>,
}

/// An issue that ran when afterhours ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Interrupted {
    /// Its last step in the run log.
    step: StepRecord,
    /// What it was taken for, which may be off since.
    entry: Entry,
}

/// The issues a restart goes on with, the one that started first on top, and those that were
/// ending: stopped or failed, and maybe not assigned yet. The run log forgets the others.
fn interrupted(store: &mut Store, kept: &Kept) -> anyhow::Result<(Vec<Interrupted>, Vec<Unended>)> {
    let mut last = store.last_steps()?;
    let mut resume = Vec::new();
    let mut ending = Vec::new();
    for (issue, entry) in store.running()? {
        let last = last.remove(&issue);
        let own = kept.round_of_pr(issue).is_some();
        if let Some(step) = to_resume(kept, own, last.clone()) {
            resume.push(Interrupted { step, entry });
            continue;
        }
        let told = |kind| kept.item(issue, kind).is_some();
        let outcome = last.as_ref().and_then(|step| step.outcome);
        let stopped = told(ItemKind::Stopped);
        let known = stopped || told(ItemKind::Failed) || told(ItemKind::Question);
        match (&last, outcome) {
            (Some(step), None) => {
                store.end_step(step.id, now_unix(), Outcome::Killed)?;
            }
            // The Stop came between two steps. The run log has to say so, or the PR could
            // land.
            (_, None | Some(Outcome::Done)) if stopped => {
                let row = store.start_step(&NewStep {
                    issue,
                    step: Step::Ci,
                    attempt: store.next_attempt(issue, Step::Ci)?,
                    session_id: None,
                    worktree: last.as_ref().and_then(|step| step.worktree.clone()),
                    branch: last.as_ref().and_then(|step| step.branch.clone()),
                    started_at: now_unix(),
                })?;
                store.end_step(row, now_unix(), Outcome::Killed)?;
            }
            (_, Some(Outcome::Killed | Outcome::Failed)) => {}
            (_, Some(Outcome::Stopped)) if !known => {}
            _ => {
                store.set_ended(issue)?;
                continue;
            }
        }
        let how = match outcome {
            Some(Outcome::Stopped) => Ending::Stopped(None),
            Some(Outcome::Failed) => Ending::Failed(FAILED_BEFORE_RESTART.to_owned()),
            _ => Ending::Killed,
        };
        ending.push(Unended {
            issue,
            entry,
            ending: (!known).then_some(how),
        });
    }
    resume.sort_by_key(|interrupted| interrupted.step.id);
    Ok((resume, ending))
}

/// Loads the state from the run log and starts the driver on it: the task that owns the state,
/// the poller that reads `github`, and the worker that takes issues through their steps. What
/// ran when afterhours ended goes on. All run until [`Handle::close`], or until every handle is
/// dropped.
pub async fn start<G: Github, R: Runner, W: Workspace>(
    store: Store,
    github: Arc<G>,
    runner: Arc<R>,
    workspace: Arc<W>,
    machine: Machine,
    config: DriverConfig,
) -> anyhow::Result<Handle> {
    let mut store = store;
    let place = Arc::clone(&workspace);
    let mut settings = config.settings.clone();
    let (gated, watched) = in_state(&settings.borrow_and_update());
    let loaded = task::spawn_blocking(move || {
        // The project's folder may be another one than the last time.
        store.set_worktrees(|branch| place.path(branch))?;
        let kept = store.load()?;
        let (resume, ending) = interrupted(&mut store, &kept)?;
        let mut state = DriverState {
            kept,
            to_resume: resume.iter().map(|on| on.step.issue).collect(),
            steps: Arc::new(store.all_steps()?),
            gated,
            watched,
            ..DriverState::default()
        };
        // The issues a pause waited for may have ended.
        state::rest(&mut state);
        anyhow::Ok((store, state, resume, ending))
    });
    let (store, state, resume, ending) = loaded.await??;

    let store: SharedStore = Arc::new(Mutex::new(Some(store)));
    let shared = Arc::new(Shared::default());
    let (orders_tx, orders) = mpsc::channel(16);
    let (readings_tx, readings) = mpsc::channel(4);
    let (events_tx, events) = mpsc::channel(16);
    let (nows_tx, nows) = mpsc::unbounded_channel();
    let (state_tx, state) = watch::channel(state);
    let sight = Arc::new(Sight {
        reader: github::Reader::new(Arc::clone(&github)),
        github: Arc::clone(&github),
        store: Arc::clone(&store),
        shared: Arc::clone(&shared),
        state: state.clone(),
        readings: readings_tx,
    });
    let broken = Arc::new(Notify::new());
    let driver = Driver {
        broken: Arc::clone(&broken),
        state: state_tx,
        store: Arc::clone(&store),
        shared: Arc::clone(&shared),
        orders,
        readings,
        events,
        nows,
        settings,
    };
    let worker = Arc::new(Worker {
        github,
        sight: Arc::clone(&sight),
        runner: Arc::clone(&runner),
        workspace,
        machine: machine.clone(),
        store: Arc::clone(&store),
        config: config.clone(),
        events: events_tx,
        nows: nows_tx,
        state: state.clone(),
        shared: Arc::clone(&shared),
    });
    let (over, ends) = watch::channel(false);
    let span = config.span();
    let alarm = Alarm(Arc::clone(&broken));
    let work = async move {
        let _alarm = alarm;
        worker.work(resume, ending, ends).await;
    };
    let alarm = Alarm(broken);
    let polls = poll(Arc::clone(&sight), config.clone());
    let polls = async move {
        let _alarm = alarm;
        polls.await;
    };
    let tasks = handle::Tasks {
        worker: tokio::spawn(work.instrument(span.clone())),
        others: vec![
            tokio::spawn(polls.instrument(span.clone())),
            tokio::spawn(driver.drive().instrument(span)),
        ],
    };
    Ok(Handle::new(
        orders_tx, state, store, sight, runner, shared, machine, config, over, tasks,
    ))
}

/// What the state has of the settings: whether there is a gate, and which files the owner wants
/// to hear of.
fn in_state(settings: &ProjectSettings) -> (bool, Watched) {
    (settings.gate.is_some(), Watched::of(settings))
}

/// Ends the driver task when the worker or the poller breaks: held by one of them, it is
/// dropped in the panic. The state ends with that task, so whoever shows the project notices.
struct Alarm(Arc<Notify>);

impl Drop for Alarm {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.notify_one();
        }
    }
}

/// The task that owns the state: it takes one thing at a time, writes the run log and then
/// shows the result.
struct Driver {
    state: watch::Sender<DriverState>,
    store: SharedStore,
    shared: Arc<Shared>,
    orders: mpsc::Receiver<Request>,
    readings: mpsc::Receiver<Reading>,
    events: mpsc::Receiver<Report>,
    nows: mpsc::UnboundedReceiver<Nowadays>,
    settings: watch::Receiver<ProjectSettings>,
    /// See [`Alarm`].
    broken: Arc<Notify>,
}

impl Driver {
    async fn drive(mut self) {
        loop {
            tokio::select! {
                biased;
                () = self.broken.notified() => {
                    tracing::error!("a part of the driver broke, so all of it ends");
                    return;
                }
                // What a session did comes before the event that says it is over.
                Some((issue, now)) = self.nows.recv() => self.show(issue, now),
                Ok(()) = self.settings.changed() => {
                    let now = in_state(&self.settings.borrow_and_update());
                    self.state.send_if_modified(|state| {
                        let changed = (state.gated, &state.watched) != (now.0, &now.1);
                        (state.gated, state.watched) = now;
                        changed
                    });
                }
                order = self.orders.recv() => {
                    let Some((order, reply)) = order else { return };
                    let result = self.order(order).await;
                    // The sender may have gone away; the order was still applied.
                    let _ = reply.send(result);
                }
                Some((event, applied)) = self.events.recv() => {
                    self.event(event).await;
                    let _ = applied.send(());
                }
                Some((read, took)) = self.readings.recv() => {
                    let fresh = read.epoch == self.shared.epoch.load(Ordering::SeqCst);
                    if fresh {
                        self.reading(read).await;
                    }
                    let _ = took.send(fresh);
                }
            }
        }
    }

    fn show(&self, issue: u64, now: Option<String>) {
        self.state.send_if_modified(|state| {
            let running = state.running.iter_mut().find(|on| on.issue == issue);
            let changed = running.as_ref().is_some_and(|on| on.now != now);
            if let Some(running) = running {
                running.now = now;
            }
            changed
        });
    }

    async fn order(&self, order: Order) -> Result<(), ActError> {
        let mut next = self.state.borrow().clone();
        apply(&mut next, order.clone(), now_unix())?;
        // A talk ends with the app, and the run log knows nothing of it: one that cannot end
        // would hold its issue for good.
        let saved = self.save(&mut next, None, None).await;
        saved.map_err(|text| ActError {
            kind: ActErrorKind::Storage,
            text,
        })?;
        self.state.send_replace(next);
        self.shared.kills().obey(&order);
        // The owner dealt with what GitHub refused: it is worth another try.
        let settled = match order {
            Order::Dismiss { issue, .. } => issue,
            Order::GivenBack { issue, .. } => Some(issue),
            _ => return Ok(()),
        };
        let mut retry = self.shared.retry.lock().expect("lock poisoned");
        retry.extend(settled);
        self.shared.refresh.notify_one();
        Ok(())
    }

    async fn event(&self, event: Event) {
        log_event(&event);
        let mut next = self.state.borrow().clone();
        let started = match &event {
            Event::Started { running, .. } => Some((running.issue, running.entry.clone())),
            _ => None,
        };
        let ended = match &event {
            Event::Ended { issue, .. } | Event::Over { issue } => Some(*issue),
            _ => None,
        };
        let steps_of = match &event {
            Event::Step { issue, .. } => Some(*issue),
            _ => ended.or(started.as_ref().map(|(issue, _)| *issue)),
        };
        apply_event(&mut next, event, now_unix());
        // One the state did not take is not running.
        let started = started.filter(|(issue, _)| next.runs(*issue));
        if let Some(issue) = steps_of {
            let steps = with_store(&self.store, move |store| store.steps_for_issue(issue)).await;
            match steps {
                Ok(steps) => {
                    Arc::make_mut(&mut next.steps).insert(issue, steps);
                }
                Err(error) => tracing::error!("cannot read the run log: {error:#}"),
            }
        }
        // What happened, happened: it shows even if the run log missed it.
        let _ = self.save(&mut next, started, ended).await;
        if ended.is_some() {
            self.shared.outdated();
        }
        self.state.send_if_modified(|state| {
            let changed = *state != next;
            *state = next;
            changed
        });
    }

    async fn reading(&self, read: Read) {
        if let Err(error) = &read.result {
            tracing::warn!("cannot read GitHub: {}", error.text);
        }
        let mut next = self.state.borrow().clone();
        let (good, epoch) = (read.result.is_ok(), read.epoch);
        apply_read(&mut next, read, now_unix());
        let _ = self.save(&mut next, None, None).await;
        let renamed = state::renamed(&self.state.borrow().kept, &next.kept.milestones);
        self.state.send_replace(next);
        if !renamed.is_empty() {
            self.shared.busy.send_modify(|busy| {
                for on in busy.values_mut() {
                    on.entry = on.entry.renamed(&renamed);
                }
            });
        }
        if good {
            self.shared.shown.store(epoch, Ordering::SeqCst);
        }
    }

    /// Writes what `next` has to keep, if that changed, and notes in it whether that worked.
    async fn save(
        &self,
        next: &mut DriverState,
        started: Option<(u64, Entry)>,
        ended: Option<u64>,
    ) -> Result<(), String> {
        let same = {
            let before = self.state.borrow();
            before.kept == next.kept && before.log_error.is_none()
        };
        if same && started.is_none() && ended.is_none() {
            return Ok(());
        }
        let kept = next.kept.clone();
        let saved = with_store(&self.store, move |store| {
            let started = started.as_ref().map(|(issue, entry)| (*issue, entry));
            store.save(&kept, started, ended)
        });
        next.log_error = saved.await.err().map(|error| format!("{error:#}"));
        match &next.log_error {
            None => Ok(()),
            Some(error) => {
                tracing::error!("cannot write the run log: {error}");
                Err(error.clone())
            }
        }
    }
}

/// Reads GitHub again and again, as often as [`pace`] says, and at once when somebody asks.
/// Ends when the driver task has ended.
async fn poll<G: Github>(sight: Arc<Sight<G>>, config: DriverConfig) {
    let mut state = sight.state.clone();
    let mut focused = sight.shared.focused.subscribe();
    loop {
        let _ = sight.look().await;
        let read_at = Instant::now();
        sight.shared.polls.send_modify(|count| *count += 1);
        loop {
            let pace = pace(
                &state.borrow_and_update(),
                *focused.borrow_and_update(),
                &config,
            );
            tokio::select! {
                () = tokio::time::sleep_until(read_at + pace) => break,
                () = sight.shared.refresh.notified() => break,
                changed = state.changed() => if changed.is_err() {
                    return;
                },
                // The sender lives as long as this does.
                _ = focused.changed() => {}
            }
        }
    }
}

/// The time from one read of GitHub to the next.
fn pace(state: &DriverState, focused: bool, config: &DriverConfig) -> Duration {
    let on = state.kept.on().next().is_some();
    if focused || state.waits_for_ci() {
        config.interval
    } else if on
        || !state.running.is_empty()
        || !state.to_resume.is_empty()
        // It may be back in a moment, and the owner reads that it is away.
        || state.read_error.is_some()
    {
        config.slow_interval
    } else {
        config.idle_interval
    }
}
