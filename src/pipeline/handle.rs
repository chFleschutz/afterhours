//! The way in from outside: what the owner does about a project ([`Handle::act`]), its state,
//! and its end ([`Handle::close`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::Instrument;

use super::prompts::{TALK_INTRO, session_id_of, talk_note, transcript_of};
use super::{
    DriverConfig, HandingBack, Listener, Request, Shared, SharedStore, Sight, Talking,
    default_branch, with_store,
};
use crate::clock::now_unix;
use crate::github::{Github, Issue, MergeMethod, NewLabel, PrState, is_offline};
use crate::landing::{self, Landing, OwnerMerge};
use crate::machine::Machine;
use crate::model::{Act, ActError, ActErrorKind, Subject, TurnKind};
use crate::picker::{self, Busy, Held, NEEDS_DESIGN, Scene, open_pr};
use crate::runner::{self, End, Feed, Inbox, KillSwitch, News, RunSpec, Runner, Terminal};
use crate::state::{
    Approval, DriverState, Entry, ItemKind, Order, Round, Running, Talk, cannot_continue,
    free_name, in_terminal, last_steps, rejected, round_names, taken_elsewhere,
};
use crate::store::Store;
use crate::transcript;

/// How long a hand-back waits for a stopped issue's session to end.
const STOP_WAIT: Duration = Duration::from_secs(20);
/// How long [`Handle::close`] lets what the owner did last come to its end.
const CLOSE_WAIT: Duration = Duration::from_secs(10);
/// The longest message to a session, in characters.
pub(super) const MAX_REPLY: usize = 60_000;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type Done<T = ()> = Result<T, ActError>;

/// What the owner's orders need of GitHub, for a [`Handle`] that does not name the [`Github`]
/// it was built with. The answers are texts for the owner.
trait Remote: Send + Sync {
    fn look(&self) -> BoxFuture<'_, Done<DriverState>>;
    /// Removes `needs-design` from an issue or a PR, and `owner` from its assignees when given.
    fn hand_back<'a>(&'a self, issue: u64, owner: Option<&'a str>) -> BoxFuture<'a, Done>;
    fn unassign<'a>(&'a self, issue: u64, owner: &'a str) -> BoxFuture<'a, Done>;
    /// Makes the label the owner's answers wait on, when the repository lacks it.
    fn ready_label(&self) -> BoxFuture<'_, Done>;
    /// Makes the first of the branches that nothing on GitHub uses, at the default branch's
    /// head, and returns its name.
    fn new_branch(&self, names: Vec<String>) -> BoxFuture<'_, Done<String>>;
    fn delete_branch<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Done>;
    fn update_branch<'a>(&'a self, pr: u64, head: &'a str) -> BoxFuture<'a, Done>;
    /// How a PR merges into `branch`, out of the repository's `methods`.
    fn method<'a>(
        &'a self,
        methods: &'a [MergeMethod],
        branch: &'a str,
    ) -> BoxFuture<'a, MergeMethod>;
    fn merge<'a>(&'a self, pr: u64, head: &'a str, method: MergeMethod) -> BoxFuture<'a, Done>;
}

fn github_error(error: anyhow::Error) -> ActError {
    let text = match is_offline(&error) {
        true => "GitHub cannot be reached: try again in a moment.".to_owned(),
        false => sentence(&format!("{error:#}")),
    };
    ActError {
        kind: ActErrorKind::Github,
        text,
    }
}

/// `text` with a capital at its start and a full stop at its end.
fn sentence(text: &str) -> String {
    let mut chars = text.trim().trim_end_matches('.').chars();
    let first = chars.next().map(|first| first.to_uppercase().to_string());
    format!("{}{}.", first.unwrap_or_default(), chars.as_str())
}

impl<G: Github> Remote for Sight<G> {
    fn look(&self) -> BoxFuture<'_, Done<DriverState>> {
        Box::pin(async move { Sight::look(self).await.map_err(github_error) })
    }

    fn hand_back<'a>(&'a self, issue: u64, owner: Option<&'a str>) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            let removed = self.github.remove_label(issue, NEEDS_DESIGN).await;
            removed.map_err(github_error)?;
            match owner {
                Some(owner) => self.unassign(issue, owner).await,
                None => Ok(()),
            }
        })
    }

    fn unassign<'a>(&'a self, issue: u64, owner: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            let unassigned = self.github.unassign(issue, owner).await;
            unassigned.map_err(github_error)
        })
    }

    fn ready_label(&self) -> BoxFuture<'_, Done> {
        Box::pin(async move {
            let labels = self.github.labels().await.map_err(github_error)?;
            if labels
                .iter()
                .any(|name| name.eq_ignore_ascii_case(NEEDS_DESIGN))
            {
                return Ok(());
            }
            let label = NewLabel {
                name: NEEDS_DESIGN.to_owned(),
                color: "d93f0b".to_owned(),
                description: "afterhours skips it until the owner answers and removes the label"
                    .to_owned(),
            };
            self.github.create_label(&label).await.map_err(github_error)
        })
    }

    fn new_branch(&self, names: Vec<String>) -> BoxFuture<'_, Done<String>> {
        Box::pin(async move {
            let read = self.reader.read(&names).await.map_err(github_error)?;
            let Some(name) = free_name(names, &read) else {
                return rejected("Every name for the milestone's branch is taken on GitHub.");
            };
            let head = &read.repo.default_head;
            let made = self.github.create_branch(&name, head).await;
            made.map_err(github_error)?;
            Ok(name)
        })
    }

    fn delete_branch<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            let deleted = self.github.delete_branch(name).await;
            deleted.map_err(github_error)
        })
    }

    fn update_branch<'a>(&'a self, pr: u64, head: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            let updated = self.github.update_branch(pr, head).await;
            updated.map_err(github_error)
        })
    }

    fn method<'a>(
        &'a self,
        methods: &'a [MergeMethod],
        branch: &'a str,
    ) -> BoxFuture<'a, MergeMethod> {
        Box::pin(Sight::method(self, methods, branch))
    }

    fn merge<'a>(&'a self, pr: u64, head: &'a str, method: MergeMethod) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            let merged = self.github.merge(pr, head, method).await;
            merged.map_err(github_error)
        })
    }
}

/// The sessions the owner talks to, for a [`Handle`] that does not name the [`Runner`] it was
/// built with.
trait Sessions: Send + Sync {
    fn resume<'a>(
        &'a self,
        session_id: &'a str,
        spec: RunSpec,
    ) -> BoxFuture<'a, anyhow::Result<runner::Outcome>>;
    fn can_resume_in(&self, cwd: &Path) -> anyhow::Result<()>;
    fn open_terminal(&self, terminal: Terminal) -> BoxFuture<'_, anyhow::Result<()>>;
}

impl<R: Runner> Sessions for R {
    fn resume<'a>(
        &'a self,
        session_id: &'a str,
        spec: RunSpec,
    ) -> BoxFuture<'a, anyhow::Result<runner::Outcome>> {
        Box::pin(Runner::resume(self, session_id, spec))
    }

    fn can_resume_in(&self, cwd: &Path) -> anyhow::Result<()> {
        Runner::can_resume_in(self, cwd)
    }

    fn open_terminal(&self, terminal: Terminal) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(Runner::open_terminal(self, terminal))
    }
}

/// The driver's own tasks, for [`Handle::close`].
pub(super) struct Tasks {
    pub worker: JoinHandle<()>,
    /// The poller, then the driver task.
    pub others: Vec<JoinHandle<()>>,
}

/// What ends with the project.
struct Life {
    /// Tells the worker to end, with the issues it runs.
    over: watch::Sender<bool>,
    tasks: Mutex<Option<Tasks>>,
    /// The owner's orders under way and the sessions that answer them; `None` once the project
    /// is closing and takes no more.
    acts: Mutex<Option<JoinSet<()>>>,
    /// The sessions shown in a terminal. Their windows stay open on their own.
    terminals: Mutex<JoinSet<()>>,
    /// Held while the project closes, so a second one waits for the first.
    closing: tokio::sync::Mutex<()>,
}

/// The way to the driver of one project. Cheap to clone.
#[derive(Clone)]
pub struct Handle {
    orders: mpsc::Sender<Request>,
    state: watch::Receiver<DriverState>,
    store: SharedStore,
    remote: Arc<dyn Remote>,
    sessions: Arc<dyn Sessions>,
    pub(super) shared: Arc<Shared>,
    machine: Machine,
    config: DriverConfig,
    life: Arc<Life>,
}

impl Handle {
    #[allow(clippy::too_many_arguments)] // Only `start` calls it.
    pub(super) fn new<G: Github, R: Runner>(
        orders: mpsc::Sender<Request>,
        state: watch::Receiver<DriverState>,
        store: SharedStore,
        sight: Arc<Sight<G>>,
        runner: Arc<R>,
        shared: Arc<Shared>,
        machine: Machine,
        config: DriverConfig,
        over: watch::Sender<bool>,
        tasks: Tasks,
    ) -> Self {
        Self {
            orders,
            state,
            store,
            remote: sight,
            sessions: runner,
            shared,
            machine,
            config,
            life: Arc::new(Life {
                over,
                tasks: Mutex::new(Some(tasks)),
                acts: Mutex::new(Some(JoinSet::new())),
                terminals: Mutex::default(),
                closing: tokio::sync::Mutex::default(),
            }),
        }
    }

    /// The current state.
    pub fn state(&self) -> DriverState {
        self.state.borrow().clone()
    }

    /// A receiver that sees every state change.
    pub fn subscribe(&self) -> watch::Receiver<DriverState> {
        self.state.clone()
    }

    /// Whether the owner looks at the project now: then it is read from GitHub more often, and
    /// at once when the last read is old.
    pub fn focused(&self, on: bool) {
        self.shared.focused.send_replace(on);
    }

    /// Does what the owner says, to its end: a window that goes away must not leave it half
    /// done.
    ///
    /// Not here: [`Act::StopNow`] (close the project, [`Store::pause`] and open it again),
    /// [`Act::Settings`], [`Act::Fix`] and [`Act::OpenWorktree`] are the app's.
    pub async fn act(&self, act: Act) -> Result<(), ActError> {
        let (reply, done) = oneshot::channel();
        let handle = self.clone();
        let work = async move {
            // Whoever asked may have gone away.
            let _ = reply.send(handle.carry_out(act).await);
        };
        if !self.spawn(work) {
            return closed();
        }
        done.await.unwrap_or_else(|_| closed())
    }

    /// Starts a task that [`Handle::close`] waits for. `false` once the project closes.
    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut acts = self.life.acts.lock().expect("lock poisoned");
        let Some(acts) = acts.as_mut() else {
            return false;
        };
        // Those that ended.
        while acts.try_join_next().is_some() {}
        acts.spawn(work.instrument(self.config.span()));
        true
    }

    async fn carry_out(&self, act: Act) -> Done {
        match act {
            Act::Run { milestone, anyway } => self.run(&milestone, anyway).await,
            Act::Pause { milestone } => {
                let entry = Entry::Milestone(milestone);
                self.send(Order::SwitchOff { entry }).await
            }
            Act::RunIssue { issue } => self.run_issue(issue).await,
            Act::PauseProject => self.send(Order::Pause).await,
            Act::ResumeProject => {
                self.send(Order::Resume).await?;
                self.shared.refresh.notify_one();
                Ok(())
            }
            Act::Continue { issue, text } => self.go_on(issue, text).await,
            Act::Ask { issue, text } => self.ask(issue, &text).await,
            Act::Stop { issue } => self.send(Order::Stop { issue }).await,
            Act::Merge { pr, head, anyway } => self.merge(pr, &head, anyway).await,
            Act::LandAnyway { issue } => self.land_anyway(issue).await,
            Act::Take { issue } => self.take(issue).await,
            Act::Dismiss { subject, kind } => self.dismiss(&subject, kind).await,
            Act::OpenTerminal { issue } => self.open_talk(issue, None).await,
            Act::Discard { milestone } => self.discard(&milestone).await,
            Act::Refresh => {
                self.shared.refresh.notify_one();
                Ok(())
            }
            Act::StopNow | Act::Settings { .. } | Act::Fix { .. } | Act::OpenWorktree { .. } => {
                rejected("The driver does not do this: the app does.")
            }
        }
    }

    /// Sends an order and waits until the driver has applied or rejected it.
    async fn send(&self, order: Order) -> Done {
        let (reply, done) = oneshot::channel();
        if self.orders.send((order, reply)).await.is_err() {
            return closed();
        }
        done.await.unwrap_or_else(|_| closed())
    }

    /// Runs `work` on the run log for an order.
    async fn stored<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
    ) -> Done<T> {
        with_store(&self.store, work)
            .await
            .map_err(|error| ActError {
                kind: ActErrorKind::Storage,
                text: sentence(&format!("the run log failed: {error:#}")),
            })
    }

    // --- What is on ---

    /// Switches a milestone on. The first time, and after its last PR merged, it gets a new
    /// branch, and without `anyway` a question when something speaks against that.
    async fn run(&self, title: &str, anyway: bool) -> Done {
        // Two clicks must not make two branches.
        let _turn = self.shared.merging.lock().await;
        let state = self.remote.look().await?;
        let entry = Entry::Milestone(title.to_owned());
        let snapshot = state
            .snapshot
            .as_ref()
            .expect("a good look has read GitHub");
        if state.kept.round(title).is_some() {
            return self.switch_on(entry, None).await;
        }
        let Some(milestone) = snapshot.milestone(title) else {
            return rejected(format!("No open milestone is called {title}."));
        };
        if milestone.open_issues == 0 {
            return rejected("It has no open issue.");
        }
        if !snapshot.repo.can_push {
            return rejected(format!("You cannot write to {}.", snapshot.repo.name));
        }
        if let Some(pr) = taken_elsewhere(title, snapshot, &state.kept.rounds) {
            return rejected(format!(
                "#{pr} is already open for this milestone, merge or close it first."
            ));
        }
        if !anyway {
            let scene = Scene {
                snapshot,
                kept: &state.kept,
                owner: &self.config.owner,
                log: &last_steps(&state),
                busy: &[],
            };
            let against = picker::against_running(milestone, &scene);
            if !against.is_empty() {
                return Err(ActError {
                    kind: ActErrorKind::Confirm,
                    text: picker::before_running(title, &against),
                });
            }
        }
        self.remote.ready_label().await?;
        let names = round_names(title, milestone.number, &state.kept.rounds);
        let branch = self.remote.new_branch(names).await?;
        let round = Round::new(title, &branch, now_unix());
        let on = self.switch_on(entry, Some(round)).await;
        if on.is_err() {
            // Without the round nobody would ever use it.
            let _ = self.remote.delete_branch(&branch).await;
        }
        on
    }

    async fn switch_on(&self, entry: Entry, round: Option<Round>) -> Done {
        self.send(Order::SwitchOn { entry, round }).await?;
        self.shared.outdated();
        Ok(())
    }

    /// Runs one issue by itself.
    async fn run_issue(&self, issue: u64) -> Done {
        let state = self.remote.look().await?;
        let snapshot = state
            .snapshot
            .as_ref()
            .expect("a good look has read GitHub");
        let Some(found) = snapshot.issue(issue) else {
            return rejected(format!("#{issue} is not open."));
        };
        if state.kept.is_on(&Entry::Issue(issue)) {
            return self.switch_on(Entry::Issue(issue), None).await;
        }
        if !snapshot.repo.can_push {
            return rejected(format!("You cannot write to {}.", snapshot.repo.name));
        }
        let owner = &self.config.owner;
        let mine = |login: &String| login.eq_ignore_ascii_case(owner);
        let (held, off) = self.held(&state, found);
        let why = match held {
            Some(Held::Busy) => format!("#{issue} runs already."),
            Some(Held::Landed) => format!("#{issue} is in its milestone's branch already."),
            Some(Held::NeedsDesign) => format!("#{issue} needs a decision from you first."),
            Some(Held::Assigned(logins)) if !logins.iter().all(mine) => {
                format!("#{issue} is assigned to {}.", logins.join(", "))
            }
            Some(held @ (Held::NotByOwner(_) | Held::Idea | Held::Outline | Held::Pr(_)))
                if state.last_step(issue).is_none() =>
            {
                format!("{held}.")
            }
            // It would start from another branch than its first run did.
            _ if state.last_step(issue).is_some() => {
                format!("#{issue} ran before: continue it instead.")
            }
            // It would look switched on and never start.
            Some(Held::Blocked(_)) if !off.is_empty() => {
                let off: Vec<String> = off.iter().map(|blocker| format!("#{blocker}")).collect();
                let are = if off.len() == 1 { "is" } else { "are" };
                let off = off.join(", ");
                format!("#{issue} waits for {off}, which {are} not switched on.")
            }
            _ => String::new(),
        };
        if !why.is_empty() {
            return rejected(why);
        }
        self.remote.ready_label().await?;
        if !found.assignees.is_empty() {
            self.remote.unassign(issue, owner).await?;
        }
        self.switch_on(Entry::Issue(issue), None).await
    }

    /// Why the issue does not start now, and those it waits for that nothing switched on.
    fn held(&self, state: &DriverState, issue: &Issue) -> (Option<Held>, Vec<u64>) {
        let Some(snapshot) = state.snapshot.as_ref() else {
            return (None, Vec::new());
        };
        let scene = Scene {
            snapshot,
            kept: &state.kept,
            owner: &self.config.owner,
            log: &last_steps(state),
            busy: &self.shared.busy(),
        };
        (
            picker::held(issue, &scene),
            picker::blockers_off(issue, &scene),
        )
    }

    /// Throws a milestone's round away. The worker closes the PR and removes what it left, as
    /// soon as GitHub answers.
    async fn discard(&self, title: &str) -> Done {
        let _turn = self.shared.merging.lock().await;
        let mut state = self.state();
        if state.snapshot.is_none() {
            // The project was opened just now, and nobody knows yet what of it ran before.
            state = self.remote.look().await?;
        }
        let Some(round) = state.kept.round(title) else {
            return rejected(format!("{title} has no branch to discard."));
        };
        let entry = Entry::Milestone(title.to_owned());
        let busy = self.shared.busy();
        if let Some(on) = busy.iter().find(|on| on.entry == entry) {
            let what = match on.own {
                true => "Its own work".to_owned(),
                false => format!("#{}", on.number),
            };
            return rejected(format!("{what} still runs: stop it first."));
        }
        // Resume must not go on with these on a branch that is gone.
        let mut cut_off = state.to_resume.clone();
        cut_off.retain(|issue| state.entry_of(*issue).0 == entry);
        let forget = move |store: &mut Store| {
            let mut issues = cut_off.iter();
            issues.try_for_each(|issue| store.set_ended(*issue))
        };
        self.stored(forget).await?;
        let branch = round.branch.clone();
        self.send(Order::Discard { branch }).await?;
        self.shared.outdated();
        Ok(())
    }

    // --- An issue goes on ---

    /// Gives an issue, or a milestone's own work, back to the driver with the owner's words for
    /// its next session. They do not go on GitHub: the session notes there what it decides.
    async fn go_on(&self, issue: u64, text: Option<String>) -> Done {
        let text = text.filter(|text| !text.trim().is_empty());
        let text = text.as_deref().map(message).transpose()?;
        let _held = self.hold_back(issue).await?;
        self.forget_unsent(issue).await?;
        let id = match text {
            // Before GitHub: once the issue is handed back, it may start.
            Some(text) => {
                let add = move |store: &mut Store| store.add_message(issue, &text);
                self.stored(add).await?
            }
            None => None,
        };
        // Also what the owner said before and no session read.
        let words = self.stored(move |store| store.has_message(issue)).await?;
        let given = self.give_back(issue, words).await;
        if let (Err(error), Some(id)) = (&given, id)
            && error.kind == ActErrorKind::Github
        {
            let mut unsent = self.shared.unsent.lock().expect("lock poisoned");
            unsent.insert(issue, id);
        }
        given
    }

    /// Drops the words whose hand-back failed: the owner hands the issue back anew, maybe with
    /// others.
    async fn forget_unsent(&self, issue: u64) -> Done {
        let unsent = {
            let mut unsent = self.shared.unsent.lock().expect("lock poisoned");
            unsent.remove(&issue)
        };
        match unsent {
            Some(id) => self.stored(move |store| store.drop_message(id)).await,
            None => Ok(()),
        }
    }

    /// Keeps the worker off an issue for its hand-back. Rejects one that still runs, whose PR
    /// just merged or that the driver could do nothing with: nobody would read the owner's
    /// words.
    async fn hold_back(&self, issue: u64) -> Done<HandingBack> {
        let mut state = self.state();
        if state.snapshot.is_none() {
            // The project was opened just now.
            state = self.remote.look().await?;
        }
        if state.runs(issue) {
            return rejected(format!("#{issue} runs already."));
        }
        self.until_free(issue, &state).await?;
        let Some(held) = self.shared.hold_back(issue) else {
            return rejected(format!("#{issue} goes on already."));
        };
        // A merge under way comes first. Not before the issue is free: one that is stopping
        // may wait for its turn too.
        drop(self.shared.merging.lock().await);
        if self.shared.is_outdated() {
            self.remote.look().await?;
        }
        match cannot_continue(&self.state(), issue, &self.config.owner) {
            Some(reason) => rejected(reason),
            None => Ok(held),
        }
    }

    /// Waits until nothing works on an issue that does not run. Rejects one whose session is
    /// with the owner.
    async fn until_free(&self, issue: u64, state: &DriverState) -> Done {
        match state.talk(issue) {
            Some(talk) if talk.terminal => return rejected(in_terminal(issue)),
            Some(_) => {
                return rejected(format!(
                    "The session of #{issue} still answers you: wait until it is done, or stop it."
                ));
            }
            None => {}
        }
        // Right after a Stop the worker still ends the session and keeps the issue assigned.
        let mut busy = self.shared.busy.subscribe();
        let ended = async { busy.wait_for(|on| !on.contains_key(&issue)).await.is_ok() };
        if tokio::time::timeout(STOP_WAIT, ended).await.is_err() {
            return rejected(format!(
                "#{issue} is still stopping: try again in a moment."
            ));
        }
        Ok(())
    }

    async fn give_back(&self, issue: u64, words: bool) -> Done {
        let state = self.state();
        let own = state
            .kept
            .round_of_pr(issue)
            .map(|round| round.milestone.clone());
        let owner = own.is_none().then_some(self.config.owner.as_str());
        self.remote.hand_back(issue, owner).await?;
        // One that a restart was to go on with starts from what the owner says now.
        self.stored(move |store| store.set_ended(issue)).await?;
        self.shared.outdated();
        let on = match own {
            Some(milestone) => Some(Entry::Milestone(milestone)),
            None => entry_to_go_on(&state, issue),
        };
        self.send(Order::GivenBack { issue, on, words }).await
    }

    /// Takes an issue that is assigned to the owner for the driver.
    async fn take(&self, issue: u64) -> Done {
        let state = self.state();
        if state.runs(issue) {
            return rejected(format!("#{issue} runs already."));
        }
        self.until_free(issue, &state).await?;
        self.remote.unassign(issue, &self.config.owner).await?;
        self.shared.outdated();
        Ok(())
    }

    /// Lets an issue's PR land as the owner sees it now, over comments and open findings. With
    /// the number of a round's PR: takes the round as it is, though issues are missing.
    async fn land_anyway(&self, issue: u64) -> Done {
        let owner = &self.config.owner;
        // The page did not show them what somebody wrote since the last read.
        let seen = self.state().issue(issue);
        let seen = seen.and_then(|issue| Some(landing::said(&issue, open_pr(&issue)?, owner)));
        let _turn = self.shared.merging.lock().await;
        let mut state = self.remote.look().await?;
        if state.runs(issue) {
            return rejected(format!("#{issue} still runs."));
        }
        if state.kept.round_of_pr(issue).is_some() {
            if state.kept.item(issue, ItemKind::Look).is_none() {
                return rejected(format!("#{issue} does not wait for you."));
            }
            self.send(Order::Accept { pr: issue }).await?;
            self.shared.outdated();
            return Ok(());
        }
        let pr = state
            .issue(issue)
            .and_then(|issue| open_pr(&issue).cloned());
        let Some(pr) = pr else {
            return rejected(format!("#{issue} has no PR to land."));
        };
        let snapshot = state
            .snapshot
            .as_ref()
            .expect("a good look has read GitHub");
        let found = snapshot.issue(issue).expect("its PR was just found");
        let word = Approval {
            head: pr.head_commit.clone(),
            said: seen.unwrap_or_else(|| landing::said(found, &pr, owner)),
        };
        state.kept.approved.insert(pr.number, word.clone());
        let scene = Scene {
            snapshot,
            kept: &state.kept,
            owner,
            log: &last_steps(&state),
            busy: &[],
        };
        match landing::gate_for(found, &pr, &scene) {
            Landing::Look(reason) => rejected(format!("{reason}.")),
            Landing::Wait(reason) => rejected(format!("It cannot land: {reason}.")),
            _ => {
                let pr = pr.number;
                self.send(Order::Approve { issue, pr, word }).await?;
                self.shared.outdated();
                Ok(())
            }
        }
    }

    async fn dismiss(&self, subject: &Subject, kind: TurnKind) -> Done {
        let state = self.state();
        let astray = |issue: u64| state.kept.item(issue, ItemKind::Astray).is_some();
        let issue = match subject {
            Subject::Issue(number) => Some(*number),
            Subject::Milestone(title) => {
                let round = state.kept.round(title);
                match round.and_then(|round| round.pr) {
                    Some(pr) => Some(pr),
                    None => return rejected("It is settled already."),
                }
            }
            Subject::Project => None,
        };
        let kind = match kind {
            TurnKind::Question => ItemKind::Question,
            TurnKind::Failed => ItemKind::Failed,
            TurnKind::Look if issue.is_some_and(astray) => ItemKind::Astray,
            TurnKind::Look => ItemKind::Look,
            TurnKind::Paused => ItemKind::Paused,
            TurnKind::WorktreeKept => ItemKind::WorktreeKept,
            TurnKind::Merge => return rejected("It goes once you merge it or ask for changes."),
            TurnKind::Problem => return rejected("It goes once the problem is solved."),
        };
        self.send(Order::Dismiss { issue, kind }).await
    }

    // --- The owner's merge ---

    /// Merges PR `number` into the default branch, if it is still what the owner saw.
    async fn merge(&self, number: u64, head: &str, anyway: bool) -> Done {
        // What lands meanwhile comes first, and changes a milestone's PR.
        let _turn = self.shared.merging.lock().await;
        let state = self.remote.look().await?;
        let snapshot = state
            .snapshot
            .as_ref()
            .expect("a good look has read GitHub");
        let default = &snapshot.repo.default_branch;
        let Some(pr) = snapshot.pr(number) else {
            return rejected(format!("#{number} is not open."));
        };
        let round = state.kept.round_of_pr(number);
        let singles = state.kept.singles();
        let of_issue = || {
            let ran = |issue: &u64| {
                let steps = state.steps.get(issue);
                let mut steps = steps.into_iter().flatten();
                steps.any(|step| step.branch.as_ref() == Some(&pr.head_branch))
            };
            pr.closes
                .iter()
                .any(|issue| singles.contains(issue) || ran(issue))
        };
        if pr.state == PrState::Open && round.is_none() && !of_issue() {
            return rejected(format!("#{number} is not a PR of afterhours."));
        }
        if pr.base_branch != *default {
            return rejected(format!("#{number} does not merge into {default}."));
        }
        if let Some(on) = state.running.iter().find(|on| in_the_way(on, pr)) {
            return rejected(format!(
                "The session of #{} still changes it: wait for it, or stop it first.",
                on.issue
            ));
        }
        let landed = round.map(|round| landing::landings(snapshot, &round.branch));
        let before = landing::before_merging(pr, &landed.unwrap_or_default());
        // What others said on a round's issues was the owner's turn before each of them landed.
        let issues = pr.closes.iter().filter(|_| round.is_none());
        let issues: Vec<&Issue> = issues.filter_map(|issue| snapshot.issue(*issue)).collect();
        let said = landing::said_by_others(&issues, pr, &self.config.owner);
        let gate = landing::owner_gate(pr, head, &before, said, anyway);
        if let OwnerMerge::Refuse(text) = gate {
            return rejected(text);
        }
        if pr.merge_state == crate::github::MergeState::Behind {
            self.remote.update_branch(number, head).await?;
            if let Some(round) = round {
                let branch = round.branch.clone();
                self.send(Order::Updated { branch }).await?;
            }
            self.shared.outdated();
            let what = match state.gated && round.is_some() {
                true => "the gate and its checks",
                false => "its checks",
            };
            return rejected(format!(
                "It was behind {default} and is updated now. Merge it once {what} pass."
            ));
        }
        let mut known = match gate {
            OwnerMerge::Confirm(text) => vec![text],
            _ => Vec::new(),
        };
        if let Some(round) = round.filter(|_| !anyway) {
            let entry = Entry::Milestone(round.milestone.clone());
            let running = state
                .running
                .iter()
                .filter(|on| on.entry == entry && !on.own);
            known.extend(running.map(|on| format!("#{} still runs and is not in it.", on.issue)));
        }
        if !known.is_empty() {
            return Err(ActError {
                kind: ActErrorKind::Confirm,
                text: known.join(" "),
            });
        }
        let methods = &snapshot.repo.methods;
        let method = self.remote.method(methods, default).await;
        let merged = self.remote.merge(number, head, method).await;
        // Also after an error: it may have got through.
        self.shared.outdated();
        merged?;
        tracing::info!(pr = number, method = method.as_str(), "merged by the owner");
        // GitHub has it. Should this fail, the next read finds out.
        if let Some(round) = round {
            let branch = round.branch.clone();
            let _ = self.send(Order::Merged { branch }).await;
        }
        Ok(())
    }

    // --- Words to a session ---

    /// Gives the owner's words to the issue's session. One that works on its issue reads them
    /// at its next step. Any other answers them now and nothing else: the issue goes on when
    /// the owner continues it. The answer is in the session's transcript.
    async fn ask(&self, issue: u64, text: &str) -> Done {
        let text = message(text)?;
        // First in the run log: a session that is cut off before it reads this does not take
        // it along.
        let kept = match self.shared.row_of(issue) {
            Some(row) => {
                let text = text.clone();
                let add = move |store: &mut Store| store.add_told(issue, row, &text);
                Some(self.stored(add).await?)
            }
            None => None,
        };
        if self.shared.tell(issue, &text) {
            return Ok(());
        }
        if let Some(id) = kept {
            self.stored(move |store| store.drop_told(id)).await?;
        }
        self.open_talk(issue, Some(text)).await
    }

    /// Resumes the issue's newest session with the owner's words, or in a terminal without.
    async fn open_talk(&self, issue: u64, words: Option<String>) -> Done {
        let state = self.state();
        if let Some(running) = state.running.iter().find(|on| on.issue == issue) {
            return rejected(match words {
                Some(_) => no_listener(running),
                None => format!("#{issue} runs: stop it first."),
            });
        }
        self.until_free(issue, &state).await?;
        let Some(talking) = self.talk_to(issue, &state) else {
            return rejected(format!("#{issue} is just going on: try again in a moment."));
        };
        let read = move |store: &mut Store| Ok((store.steps_for_issue(issue)?, store.running()?));
        let (steps, running) = self.stored(read).await?;
        if running.iter().any(|(number, _)| *number == issue) {
            return rejected(format!(
                "#{issue} was interrupted and goes on by itself once the project runs. Write to \
                 it then."
            ));
        }
        let newest = steps.iter().rev().find_map(|step| {
            let session_id = session_id_of(&self.config.data_dir, step)?;
            Some((step, session_id))
        });
        let Some((step, session_id)) = newest else {
            return rejected(format!("No session has worked on #{issue} yet."));
        };
        let Some(worktree) = step.worktree.clone() else {
            return rejected(format!("The worktree of #{issue} is not known."));
        };
        if let Err(error) = self.sessions.can_resume_in(&worktree) {
            return rejected(format!("The session of #{issue} cannot go on: {error:#}."));
        }
        let id = session_id.clone();
        self.stored(move |store| store.set_talked_to(issue, &id))
            .await?;

        let transcript = transcript_of(&self.config.data_dir, step);
        let terminal = words.is_none();
        let on = Order::Talk(Talk {
            issue,
            transcript: transcript::name(step.step, step.attempt),
            since: now_unix(),
            terminal,
        });
        self.send(on).await?;
        let handle = self.clone();
        let talk = async move {
            let ended = match words {
                Some(words) => {
                    let end = handle.answer(issue, &session_id, words, worktree, &transcript);
                    end.await
                }
                None => {
                    note(&transcript, "opened in a terminal on the PC").await;
                    let window = handle.sessions.open_terminal(Terminal {
                        session_id,
                        cwd: worktree,
                        plugin_dir: handle.config.plugin_dir.clone(),
                        default_branch: default_branch(&handle.state()),
                    });
                    Some(match window.await {
                        Ok(()) => "the terminal is closed".to_owned(),
                        Err(error) => format!("{error:#}"),
                    })
                }
            };
            if let Some(text) = ended {
                note(&transcript, &text).await;
            }
            // Fails only when the project closes.
            let _ = handle.send(Order::TalkEnded { issue }).await;
            drop(talking);
            // The session may have pushed or commented.
            handle.shared.outdated();
        };
        if terminal {
            let mut terminals = self.life.terminals.lock().expect("lock poisoned");
            while terminals.try_join_next().is_some() {}
            terminals.spawn(talk.instrument(self.config.span()));
        } else {
            self.spawn(talk);
        }
        Ok(())
    }

    /// Keeps the worker off the issue while the owner talks to its session. `None` when the
    /// worker is on it or it is being handed back.
    fn talk_to(&self, issue: u64, state: &DriverState) -> Option<Talking> {
        let (entry, own) = state.entry_of(issue);
        let talking = Busy {
            number: issue,
            entry,
            own,
            landing: false,
            talking: true,
        };
        self.shared.take(talking).then(|| Talking {
            shared: Arc::clone(&self.shared),
            issue,
        })
    }

    /// Runs one turn of a session that answers the owner. Returns what the owner has to know
    /// when it did not end by itself.
    async fn answer(
        &self,
        issue: u64,
        session_id: &str,
        words: String,
        worktree: PathBuf,
        transcript: &Path,
    ) -> Option<String> {
        let switch = KillSwitch::default();
        let kill = switch.signal();
        let talks = |change: &mut dyn FnMut(&mut HashMap<u64, KillSwitch>)| {
            change(&mut self.shared.kills().talks);
        };
        talks(&mut |talks| {
            talks.insert(issue, switch.clone());
        });
        let inbox = Inbox::default();
        let listener = Listener {
            inbox: inbox.clone(),
            intro: TALK_INTRO,
            row: None,
        };
        let line = self.shared.listen(issue, listener);
        let machine = self.machine.clone();
        let spec = RunSpec {
            cwd: worktree,
            prompt: format!("{TALK_INTRO}\n\n{words}"),
            says: vec![words],
            inbox,
            plugin_dir: self.config.plugin_dir.clone(),
            default_branch: default_branch(&self.state()),
            transcript: transcript.to_owned(),
            timeout: self.config.step_timeout,
            kill,
            feed: Feed::new(move |news| match news {
                News::Used { five_hours, week } => machine.used(five_hours, week),
                // A talk waits for nothing, so it may be the first to find that Claude answers.
                News::Spoke => machine.try_anew(),
                News::Now(_) => {}
            }),
            // The owner decides when a talk is over.
            contract: None,
        };
        let outcome = self.sessions.resume(session_id, spec).await;
        drop(line);
        talks(&mut |talks| {
            talks.remove(&issue);
        });
        match outcome {
            Ok(outcome) => {
                if let End::UsageLimit {
                    resets_at: Some(until),
                } = outcome.end
                {
                    self.machine.limited(until);
                }
                talk_note(&outcome.end, now_unix())
            }
            Err(error) => Some(format!("the session did not start: {error:#}")),
        }
    }

    // --- The end ---

    /// Ends the driver as a crash would, only in order: the run log keeps what ran, and the
    /// next start goes on with it. Once this returns, nothing writes to GitHub or the run log,
    /// and the run log's file is free. A session's terminal window stays open.
    pub async fn close(&self) {
        let _closing = self.life.closing.lock().await;
        let acts = self.life.acts.lock().expect("lock poisoned").take();
        {
            let mut kills = self.shared.kills();
            let pass = kills.pass.take();
            let talks = kills.talks.drain().map(|(_, talk)| talk);
            let switches: Vec<KillSwitch> = talks.chain(pass).collect();
            switches.iter().for_each(KillSwitch::kill);
        }
        let mut terminals =
            std::mem::take(&mut *self.life.terminals.lock().expect("lock poisoned"));
        terminals.shutdown().await;
        if let Some(mut acts) = acts {
            // What the owner just did is worth a moment: a merge, words that are half stored.
            let ended = async { while acts.join_next().await.is_some() {} };
            let _ = tokio::time::timeout(CLOSE_WAIT, ended).await;
            acts.shutdown().await;
        }
        self.life.over.send_replace(true);
        let tasks = self.life.tasks.lock().expect("lock poisoned").take();
        if let Some(Tasks { worker, others }) = tasks {
            let _ = worker.await;
            for task in others {
                task.abort();
                let _ = task.await;
            }
        }
        // Work on the run log that was under way holds the lock until it is done, and whatever
        // comes after this finds none.
        let store = Arc::clone(&self.store);
        let taken = tokio::task::spawn_blocking(move || {
            drop(store.lock().expect("run log lock poisoned").take());
        });
        let _ = taken.await;
    }
}

fn closed<T>() -> Done<T> {
    Err(ActError {
        kind: ActErrorKind::Closed,
        text: "The project is closed.".to_owned(),
    })
}

/// The entry that has to be on for an issue the owner hands back; `None` when nothing has to
/// change. A decision for an issue that never ran only lets it run: what is off stays off.
fn entry_to_go_on(state: &DriverState, issue: u64) -> Option<Entry> {
    let found = state.issue(issue)?;
    let entry = state.kept.entry_of(&found);
    let ran = state.last_step(issue).is_some();
    if !ran && !state.kept.is_on(&entry) {
        return None;
    }
    match &entry {
        Entry::Milestone(title) if state.kept.round(title).is_none() => {
            // It has work, but no milestone's branch to go into any more.
            ran.then_some(Entry::Issue(issue))
        }
        _ => Some(entry),
    }
}

/// Whether a session that runs may still change `pr`.
fn in_the_way(running: &Running, pr: &crate::github::PullRequest) -> bool {
    let its = running.issue == pr.number || pr.closes.contains(&running.issue);
    its && !running.waits_for_ci()
}

/// Why the owner's words cannot go to a running issue now.
fn no_listener(running: &Running) -> String {
    let issue = running.issue;
    if running.runs_gate() {
        return format!("The gate of #{issue} runs: no session of it does now.");
    }
    match running.waits_for_ci() {
        true => format!("#{issue} waits for its checks: no session of it runs now."),
        false => format!("The session of #{issue} takes no message now: try again in a moment."),
    }
}

/// The owner's text without the space around it, when a session can take it.
fn message(text: &str) -> Done<String> {
    let text = text.trim();
    if text.is_empty() {
        return rejected("There are no words in it.");
    }
    if text.chars().count() > MAX_REPLY {
        return rejected(format!(
            "It is too long: a session takes {MAX_REPLY} characters at most."
        ));
    }
    Ok(text.to_owned())
}

/// Writes a line about the talk into its transcript.
async fn note(transcript: &Path, text: &str) {
    if let Err(error) = transcript::append(transcript, transcript::NOTE, text).await {
        tracing::warn!("cannot write to {}: {error}", transcript.display());
    }
}
