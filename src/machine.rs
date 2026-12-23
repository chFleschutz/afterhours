//! What all projects on this PC share: how many Claude sessions run at once, the plan's usage
//! limit and the sign-in. Every session of an issue enters through [`Machine::enter`], so two
//! projects never run more than the owner allows, and one that hits the limit or finds `claude`
//! signed out keeps the others from trying. None of that is ever an issue's failure.
//!
//! What a session finds out, such as that Claude does not answer, only a session can find to be
//! over. So after a while one of those that wait goes in and tries, while the others still
//! wait. Its first word lets all of them in.
//!
//! A place is a session that runs: an issue that waits for CI takes none. A session that only
//! answers the owner takes none either, so the owner never waits behind the work.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::clock::now_unix;
use crate::model::{Claude, Problem, ProblemKind};
use crate::runner::KillSignal;

/// The most sessions that run at once: they share one PC and one Claude plan.
pub const MOST_AT_ONCE: u32 = 4;
/// How many run at once until the owner says otherwise.
pub const DEFAULT_AT_ONCE: u32 = 2;

/// How long the wait is before the next session tries whether Claude works again, in units of
/// the first wait: the more tries were in vain, the longer.
const TRY_AGAIN_AFTER: [u32; 4] = [1, 2, 5, 10];
/// How long the one that tries keeps the others from it, in the same units. It may hang.
const TRY_FOR: u32 = 10;

/// Why a session does not start yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wait {
    /// As many sessions as the owner allows run already.
    Place,
    /// The usage limit resets at this Unix time.
    Limit(u64),
    /// `claude` cannot run; the sentence says why.
    Claude(String),
}

#[derive(Debug, Clone, Default)]
struct State {
    at_once: u32,
    used: u32,
    /// The sessions that wait to start, the first come on top.
    queue: VecDeque<u64>,
    next_ticket: u64,
    /// The issues whose first session is still to come.
    coming: u32,
    /// Its problem is what `claude auth status` says.
    claude: Claude,
    found: Option<Found>,
    /// How many sessions got through to their end.
    done: u64,
}

/// Why Claude does not work, as a session found out.
#[derive(Debug, Clone)]
struct Found {
    problem: Problem,
    /// The first wait before a session tries again.
    unit: Duration,
    /// How many tries in a row were in vain.
    tries: u32,
    /// When the next session may try.
    again: Instant,
    /// The session that tries it now.
    trying: Option<u64>,
}

impl State {
    /// Why the session with this ticket cannot start now.
    fn holds(&self, ticket: u64, now: u64) -> Option<Wait> {
        if let Some(wait) = self.closed(now) {
            return Some(wait);
        }
        if let Some(found) = &self.found
            && (Instant::now() < found.again || !self.is_first(ticket))
        {
            return Some(Wait::Claude(found.problem.text.clone()));
        }
        let free = usize::try_from(self.at_once.saturating_sub(self.used)).unwrap_or(0);
        let ahead = self.queue.iter().take_while(|on| **on != ticket).count();
        (ahead >= free).then_some(Wait::Place)
    }

    /// When this wait of a session is over although nothing changes until then.
    fn opens(&self, wait: &Wait, ticket: u64, now: u64) -> Option<Instant> {
        match wait {
            Wait::Limit(until) => {
                let left = Duration::from_secs(until.saturating_sub(now));
                Instant::now().checked_add(left)
            }
            Wait::Claude(_) if self.claude.problem.is_none() && self.is_first(ticket) => {
                self.found.as_ref().map(|found| found.again)
            }
            Wait::Claude(_) | Wait::Place => None,
        }
    }

    fn is_first(&self, ticket: u64) -> bool {
        self.queue.front() == Some(&ticket)
    }

    /// Why Claude does not work, as far as sessions know. Once it is time to try again and
    /// nobody is there who would, nobody knows.
    fn found(&self) -> Option<&Found> {
        let found = self.found.as_ref();
        found.filter(|found| {
            let is_due = Instant::now() >= found.again;
            !(is_due && self.queue.is_empty() && found.trying.is_none())
        })
    }

    fn has_room(&self) -> bool {
        // Without anybody in the line a new one may try whether Claude works again.
        let works = self.found.as_ref().is_none_or(|found| {
            let is_due = Instant::now() >= found.again;
            is_due && self.queue.is_empty()
        });
        let waiting = u32::try_from(self.queue.len()).unwrap_or(u32::MAX);
        let all = self
            .used
            .saturating_add(waiting)
            .saturating_add(self.coming);
        works && self.closed(now_unix()).is_none() && all < self.at_once
    }

    /// Why no session at all can start now, not even to try whether Claude works again.
    fn closed(&self, now: u64) -> Option<Wait> {
        if let Some(problem) = &self.claude.problem {
            return Some(Wait::Claude(problem.text.clone()));
        }
        self.claude
            .limited_until
            .filter(|until| *until > now)
            .map(Wait::Limit)
    }
}

/// See the module's text. Cheap to clone; all clones are the same PC.
#[derive(Debug, Clone)]
pub struct Machine(Arc<watch::Sender<State>>);

impl Machine {
    pub fn new(at_once: u32) -> Self {
        let state = State {
            at_once: at_once.clamp(1, MOST_AT_ONCE),
            ..State::default()
        };
        Self(Arc::new(watch::channel(state).0))
    }

    pub fn at_once(&self) -> u32 {
        self.0.borrow().at_once
    }

    /// Sessions that run already go on when it gets smaller.
    pub fn set_at_once(&self, at_once: u32) {
        let at_once = at_once.clamp(1, MOST_AT_ONCE);
        self.0.send_if_modified(|state| {
            let changed = state.at_once != at_once;
            state.at_once = at_once;
            changed
        });
    }

    /// Whether a new issue could start its session right away. Sessions of issues that are
    /// under way come first.
    pub fn has_room(&self) -> bool {
        self.0.borrow().has_room()
    }

    /// Keeps room for the first session of a new issue, which has its worktree to prepare
    /// before. `None` when there is none.
    pub fn expect_new(&self) -> Option<Coming> {
        let room = self.0.send_if_modified(|state| {
            let room = state.has_room();
            state.coming += u32::from(room);
            room
        });
        room.then(|| Coming(self.clone()))
    }

    /// The same for one that began already and comes in any case.
    pub fn expect(&self) -> Coming {
        self.0.send_modify(|state| state.coming += 1);
        Coming(self.clone())
    }

    /// Wakes whoever waits for [`Machine::has_room`] to change.
    pub fn watch(&self) -> Watch {
        Watch(self.0.subscribe())
    }

    /// Waits for a place, for the usage limit to reset and for `claude` to work, and says each
    /// new reason to wait. `None` when a kill came first. It stands in the line from the call
    /// on, also before it is awaited.
    pub fn enter(
        &self,
        kill: &KillSignal,
        waits: impl FnMut(Wait),
    ) -> impl Future<Output = Option<Place>> {
        let line = Line::join(self);
        self.wait_in(line, kill, waits)
    }

    async fn wait_in(
        &self,
        mut line: Line<'_>,
        kill: &KillSignal,
        mut waits: impl FnMut(Wait),
    ) -> Option<Place> {
        let mut changes = self.0.subscribe();
        let mut kill = kill.clone();
        let mut told = None;
        loop {
            if kill.is_requested() {
                return None;
            }
            let now = now_unix();
            let (hold, opens) = {
                let state = changes.borrow_and_update();
                let hold = state.holds(line.ticket, now);
                let opens = hold
                    .as_ref()
                    .and_then(|on| state.opens(on, line.ticket, now));
                (hold, opens)
            };
            let Some(wait) = hold else {
                if let Some(place) = line.take() {
                    return Some(place);
                }
                continue;
            };
            if told.as_ref() != Some(&wait) {
                waits(wait.clone());
                told = Some(wait);
            }
            let time = async {
                match opens {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = changes.changed() => {}
                () = time => {}
                () = kill.requested() => return None,
            }
        }
    }

    /// A session hit the usage limit, which resets at `until`. So Claude answers.
    pub fn limited(&self, until: u64) {
        self.works();
        self.change(|claude| {
            claude.limited_until = Some(claude.limited_until.map_or(until, |now| now.max(until)));
        });
    }

    /// Claude answered a session, so what sessions found is over. Everybody in the line goes in
    /// again. What `claude auth status` says stays as it is, and so does the usage limit: a
    /// session that began before it may still get its last answer.
    pub fn works(&self) {
        self.0
            .send_if_modified(|state| state.found.take().is_some());
    }

    /// The same, and the usage limit counts as over, too: the owner wants it tried, or somebody
    /// got an answer in spite of it. They may have bought more. The next session finds out.
    pub fn try_anew(&self) {
        self.works();
        self.change(|claude| claude.limited_until = None);
    }

    /// The next session tries within this time, however long it would have waited.
    pub fn try_within(&self, time: Duration) {
        self.0.send_if_modified(|state| {
            let at = Instant::now() + time;
            let later = state.found.as_mut().filter(|found| found.again > at);
            later.map(|found| found.again = at).is_some()
        });
    }

    /// How many sessions got through to their end so far.
    pub fn done(&self) -> u64 {
        self.0.borrow().done
    }

    /// What `claude` said about the plan's use, from 0 to 100.
    pub fn used(&self, five_hours: Option<f32>, week: Option<f32>) {
        self.change(|claude| {
            claude.five_hours = five_hours.or(claude.five_hours);
            claude.week = week.or(claude.week);
        });
    }

    /// What `claude auth status` says: why no session can run, and when the sign-in ends if that
    /// is soon. It only looks at this PC, so a problem that a session found stays, unless it is
    /// the one that is over here. After a new sign-in the usage limit may be another account's.
    pub fn signed_in(&self, problem: Option<Problem>, ends: Option<u64>) {
        self.0.send_if_modified(|state| {
            let was = state.claude.problem.as_ref().map(|problem| problem.kind);
            let is_over = |found: &mut Found| problem.is_none() && was == Some(found.problem.kind);
            let cleared = state.found.take_if(is_over).is_some();
            if problem.is_none() && was == Some(ProblemKind::ClaudeSignedOut) {
                state.claude.limited_until = None;
            }
            let changed = state.claude.problem != problem || state.claude.sign_in_ends != ends;
            state.claude.problem = problem;
            state.claude.sign_in_ends = ends;
            cleared || changed
        });
    }

    pub fn claude(&self) -> Claude {
        let state = self.0.borrow();
        let mut claude = state.claude.clone();
        claude.limited_until = claude.limited_until.filter(|until| *until > now_unix());
        let found = || state.found().map(|found| found.problem.clone());
        claude.problem = claude.problem.or_else(found);
        claude
    }

    fn change(&self, change: impl FnOnce(&mut Claude)) {
        self.0.send_if_modified(|state| {
            let before = state.claude.clone();
            change(&mut state.claude);
            state.claude != before
        });
    }
}

/// Sees every change of the shared state.
#[derive(Debug, Clone)]
pub struct Watch(watch::Receiver<State>);

impl Watch {
    /// Resolves at the next change; never once the machine is gone.
    pub async fn changed(&mut self) {
        if self.0.changed().await.is_err() {
            std::future::pending().await
        }
    }
}

/// A session's place in the line; it leaves the line when it is dropped.
struct Line<'a> {
    machine: &'a Machine,
    ticket: u64,
    left: bool,
}

impl<'a> Line<'a> {
    fn join(machine: &'a Machine) -> Self {
        let mut ticket = 0;
        machine.0.send_modify(|state| {
            if state.found().is_none() {
                state.found = None;
            }
            ticket = state.next_ticket;
            state.next_ticket += 1;
            state.queue.push_back(ticket);
        });
        Self {
            machine,
            ticket,
            left: false,
        }
    }

    /// Takes a place, when nothing changed since it was free.
    fn take(&mut self) -> Option<Place> {
        let taken = self.machine.0.send_if_modified(|state| {
            let free = state.holds(self.ticket, now_unix()).is_none();
            if free {
                state.queue.retain(|on| *on != self.ticket);
                state.used += 1;
                if let Some(found) = &mut state.found {
                    found.trying = Some(self.ticket);
                    found.again = Instant::now() + found.unit * TRY_FOR;
                }
            }
            free
        });
        self.left |= taken;
        taken.then(|| Place {
            machine: self.machine.clone(),
            ticket: self.ticket,
        })
    }
}

impl Drop for Line<'_> {
    fn drop(&mut self) {
        if !self.left {
            let ticket = self.ticket;
            let leave = |state: &mut State| state.queue.retain(|on| *on != ticket);
            self.machine.0.send_modify(leave);
        }
    }
}

/// Room kept for the first session of an issue, given back once this is dropped. It keeps
/// other projects from beginning more than the PC can take, but nobody in the line waits for it.
#[derive(Debug)]
pub struct Coming(Machine);

impl Drop for Coming {
    fn drop(&mut self) {
        self.0.0.send_modify(|state| state.coming -= 1);
    }
}

/// A session's place, free again once it is dropped.
#[derive(Debug)]
pub struct Place {
    machine: Machine,
    ticket: u64,
}

impl Place {
    /// The session got through to its end.
    pub fn done(self) {
        self.machine.0.send_modify(|state| state.done += 1);
        self.machine.works();
    }

    /// The session ended because Claude does not work: `problem` says why, and `times` how
    /// often this session found that so far. The next one tries after `unit`, and later the
    /// more often it was in vain.
    pub fn broke(self, problem: Problem, unit: Duration, times: u32) {
        self.machine.0.send_modify(|state| {
            let known = state.found().map(|found| (found.trying, found.tries));
            let tries = match known {
                // It ran since before. The wait for the next try is on already.
                Some((trying, _)) if trying != Some(self.ticket) => return,
                Some((_, tries)) => tries + 1,
                None => 1,
            };
            let tries = tries.max(times);
            let longest = TRY_AGAIN_AFTER.len() - 1;
            let step = usize::try_from(tries).map_or(longest, |tries| (tries - 1).min(longest));
            state.found = Some(Found {
                problem,
                unit,
                tries,
                again: Instant::now() + unit * TRY_AGAIN_AFTER[step],
                trying: None,
            });
        });
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.machine.0.send_modify(|state| {
            state.used -= 1;
            // It ended without a word about Claude, such as after a Stop: the next one tries.
            let own = state.found.as_mut();
            if let Some(found) = own.filter(|found| found.trying == Some(self.ticket)) {
                found.trying = None;
                found.again = Instant::now();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::task::JoinSet;

    use super::*;
    use crate::model::{Fix, ProblemKind};
    use crate::runner::KillSwitch;
    use crate::tools::claude_offline;

    /// The first wait before a session tries again.
    const UNIT: Duration = Duration::from_secs(60);

    fn signed_out() -> Problem {
        Problem {
            kind: ProblemKind::ClaudeSignedOut,
            text: "Claude is signed out".to_owned(),
            fix: Some(Fix::SignInClaude),
        }
    }

    /// Whether `enter` is still waiting after everything that can run has run.
    async fn waits(machine: &Machine) -> Option<Wait> {
        let mut said = None;
        let never = KillSignal::never();
        let enter = machine.enter(&never, |wait| said = Some(wait));
        let entered = tokio::time::timeout(Duration::from_millis(1), enter).await;
        if entered.is_ok() { None } else { said }
    }

    async fn enter(machine: &Machine) -> Place {
        let place = machine.enter(&KillSignal::never(), |_| {}).await;
        place.unwrap()
    }

    /// Stands in the line, and says after how many minutes it got in.
    fn stand(machine: &Machine, line: &mut JoinSet<(u64, Place)>, began: Instant) {
        let machine = machine.clone();
        line.spawn(async move {
            let place = enter(&machine).await;
            (began.elapsed().as_secs() / 60, place)
        });
    }

    #[tokio::test(start_paused = true)]
    async fn no_more_sessions_run_than_the_owner_allows() {
        let machine = Machine::new(2);
        let never = KillSignal::never();
        let first = machine.enter(&never, |_| {}).await.unwrap();
        let _second = machine.enter(&never, |_| {}).await.unwrap();
        assert!(!machine.has_room());
        assert_eq!(waits(&machine).await, Some(Wait::Place));
        drop(first);
        assert!(machine.has_room());
        assert_eq!(waits(&machine).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_that_waited_gets_the_free_place() {
        let machine = Machine::new(1);
        let never = KillSignal::never();
        let place = machine.enter(&never, |_| {}).await.unwrap();
        let (order, mut entered) = tokio::sync::mpsc::unbounded_channel();
        for number in 0..3 {
            let (machine, order) = (machine.clone(), order.clone());
            tokio::spawn(async move {
                let place = machine.enter(&KillSignal::never(), |_| {}).await;
                order.send(number).unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
                drop(place);
            });
            tokio::task::yield_now().await;
        }
        assert!(!machine.has_room(), "a session of an issue under way waits");
        drop(place);
        for number in 0..3 {
            assert_eq!(entered.recv().await, Some(number));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_that_gives_up_leaves_the_line() {
        let machine = Machine::new(1);
        let place = machine.enter(&KillSignal::never(), |_| {}).await;
        let switch = KillSwitch::default();
        let waiting = tokio::spawn({
            let (machine, signal) = (machine.clone(), switch.signal());
            async move { machine.enter(&signal, |_| {}).await.is_none() }
        });
        tokio::task::yield_now().await;
        switch.kill();
        assert!(waiting.await.unwrap());
        drop(place);
        assert!(machine.has_room());
    }

    #[tokio::test]
    async fn a_usage_limit_holds_every_project_until_it_resets() {
        let machine = Machine::new(2);
        let until = now_unix() + 3600;
        machine.limited(until);
        machine.limited(until - 60);
        assert!(!machine.has_room());
        assert_eq!(machine.claude().limited_until, Some(until));
        assert_eq!(waits(&machine).await, Some(Wait::Limit(until)));

        let over = Machine::new(2);
        over.limited(now_unix().saturating_sub(1));
        assert!(over.has_room());
        assert_eq!(over.claude().limited_until, None);
        assert_eq!(waits(&over).await, None);
    }

    /// The owner bought more, or signed in to another account.
    #[tokio::test]
    async fn a_usage_limit_is_over_before_its_reset_when_the_owner_did_something_about_it() {
        let machine = Machine::new(1);
        let until = now_unix() + 5 * 24 * 3600;
        let limited = || {
            machine.limited(until);
            // A session that ran before it still speaks.
            machine.works();
            assert_eq!(machine.claude().limited_until, Some(until));
            assert!(!machine.has_room());
        };
        limited();
        machine.try_anew();
        assert_eq!(machine.claude().limited_until, None);
        assert_eq!(waits(&machine).await, None);

        limited();
        machine.signed_in(None, Some(7));
        assert_eq!(machine.claude().limited_until, Some(until));
        machine.signed_in(Some(signed_out()), None);
        machine.signed_in(None, None);
        assert_eq!(machine.claude().limited_until, None);
        assert_eq!(waits(&machine).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn sessions_wait_while_claude_is_signed_out_and_go_on_after() {
        let machine = Machine::new(1);
        machine.signed_in(Some(signed_out()), None);
        let text = signed_out().text;
        assert_eq!(waits(&machine).await, Some(Wait::Claude(text)));
        let waiting = tokio::spawn({
            let machine = machine.clone();
            async move { machine.enter(&KillSignal::never(), |_| {}).await.is_some() }
        });
        tokio::task::yield_now().await;
        machine.signed_in(None, None);
        assert!(waiting.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn one_session_tries_while_claude_is_away_and_the_others_wait() {
        let machine = Machine::new(2);
        let began = Instant::now();
        let other = enter(&machine).await;
        enter(&machine).await.broke(claude_offline(), UNIT, 1);
        let away = Some(claude_offline());
        assert_eq!(machine.claude().problem, away);
        let text = claude_offline().text;
        assert_eq!(waits(&machine).await, Some(Wait::Claude(text)));

        let mut line = JoinSet::new();
        for _ in 0..3 {
            stand(&machine, &mut line, began);
        }
        // Another one that ran since before ends the same way: that is nothing new.
        tokio::time::sleep(UNIT / 2).await;
        other.broke(claude_offline(), UNIT, 1);
        for minute in [1, 3, 8, 18, 28] {
            let (after, tries) = line.join_next().await.unwrap().unwrap();
            assert_eq!(
                after, minute,
                "one after the other, and more and more rarely"
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(line.try_join_next().is_none(), "the others wait");
            assert_eq!(machine.claude().problem, away, "it may still be so");
            assert!(!machine.has_room());
            tries.broke(claude_offline(), UNIT, 1);
            stand(&machine, &mut line, began);
        }

        let (_, tries) = line.join_next().await.unwrap().unwrap();
        machine.works();
        assert_eq!(machine.claude().problem, None);
        assert!(line.join_next().await.is_some(), "its first word is enough");
        drop(tries);
    }

    #[tokio::test(start_paused = true)]
    async fn when_the_one_that_tries_ends_without_a_word_the_next_one_tries() {
        let machine = Machine::new(1);
        enter(&machine).await.broke(claude_offline(), UNIT, 1);
        let began = Instant::now();
        let stopped = enter(&machine).await;
        let mut line = JoinSet::new();
        stand(&machine, &mut line, began);
        tokio::time::sleep(UNIT).await;
        assert!(line.try_join_next().is_none());
        drop(stopped);
        let (after, hangs) = line.join_next().await.unwrap().unwrap();
        assert_eq!(after, 2);
        // One that hangs does not keep the others from it for ever.
        machine.set_at_once(2);
        stand(&machine, &mut line, began);
        let (after, _) = line.join_next().await.unwrap().unwrap();
        assert_eq!(after, 2 + 10);
        drop(hangs);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_breaks_again_and_again_waits_longer_each_time() {
        let machine = Machine::new(1);
        let mut waited = Vec::new();
        for times in 1..=5 {
            // It says something each time before it breaks, so nothing stands from before.
            let place = enter(&machine).await;
            machine.works();
            place.broke(claude_offline(), UNIT, times);
            let began = Instant::now();
            drop(enter(&machine).await);
            waited.push(began.elapsed().as_secs() / 60);
        }
        assert_eq!(waited, [1, 2, 5, 10, 10]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_sign_in_check_clears_only_what_it_said_itself() {
        let machine = Machine::new(1);
        // Claude refuses a sign-in that looks fine on this PC.
        enter(&machine).await.broke(signed_out(), UNIT, 1);
        machine.signed_in(None, None);
        assert_eq!(machine.claude().problem, Some(signed_out()));
        // Now it is gone here, too, and the owner signs in again.
        machine.signed_in(Some(signed_out()), None);
        machine.signed_in(None, None);
        assert_eq!(machine.claude().problem, None);
        assert_eq!(waits(&machine).await, None);

        enter(&machine).await.broke(claude_offline(), UNIT, 1);
        machine.signed_in(Some(signed_out()), None);
        assert_eq!(machine.claude().problem, Some(signed_out()));
        machine.signed_in(None, None);
        assert_eq!(machine.claude().problem, Some(claude_offline()));
        // The usage limit shows that Claude answers.
        machine.limited(now_unix().saturating_sub(1));
        assert_eq!(machine.claude().problem, None);
    }

    #[tokio::test(start_paused = true)]
    async fn when_nobody_is_left_to_try_a_new_issue_does() {
        let machine = Machine::new(2);
        enter(&machine).await.broke(claude_offline(), UNIT, 1);
        assert!(!machine.has_room());
        assert!(machine.claude().problem.is_some());
        tokio::time::sleep(UNIT).await;
        assert_eq!(machine.claude().problem, None, "nobody knows");
        assert!(machine.has_room());
        assert_eq!(waits(&machine).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn room_is_kept_for_the_issues_that_come() {
        let machine = Machine::new(2);
        let first = machine.expect_new().unwrap();
        let second = machine.expect_new().unwrap();
        assert!(machine.expect_new().is_none());
        assert!(!machine.has_room());
        assert_eq!(
            waits(&machine).await,
            None,
            "nobody in the line waits for them"
        );
        // It stands in the line before it gives its room back, so no other slips in.
        let never = KillSignal::never();
        let entering = machine.enter(&never, |_| {});
        drop(first);
        assert!(!machine.has_room());
        let _place = entering.await;
        assert!(!machine.has_room());
        drop(second);
        assert!(machine.has_room());
        let _resumed = (machine.expect(), machine.expect());
        assert!(!machine.has_room());
    }

    /// Xorshift: the same orders in every run.
    struct Picks(u64);

    impl Picks {
        fn below(&mut self, end: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % end
        }

        async fn sleep(&mut self, seconds: u64) {
            tokio::time::sleep(Duration::from_secs(self.below(seconds))).await;
        }
    }

    /// An issue's session, until it got through or the owner stops it for good.
    async fn session(machine: Machine, away: Arc<AtomicBool>, mut picks: Picks) {
        let mut times = 0;
        loop {
            let switch = KillSwitch::default();
            let stop = (picks.below(4) == 0).then(|| picks.below(900));
            let stops = async {
                match stop {
                    Some(after) => tokio::time::sleep(Duration::from_secs(after)).await,
                    None => std::future::pending().await,
                }
                switch.kill();
                std::future::pending::<()>().await;
            };
            let coming = (picks.below(2) == 0).then(|| machine.expect());
            let signal = switch.signal();
            let entering = machine.enter(&signal, |_| {});
            drop(coming);
            let place = tokio::select! {
                place = entering => place,
                () = stops => None,
            };
            let Some(place) = place else {
                if picks.below(3) == 0 {
                    return;
                }
                picks.sleep(300).await;
                continue;
            };
            picks.sleep(900).await;
            if !away.load(Ordering::SeqCst) {
                machine.works();
                place.done();
                return;
            }
            times += 1;
            match picks.below(6) {
                // Stopped, or it ended without a word.
                0 => drop(place),
                // It hangs.
                1 => picks.sleep(7200).await,
                2 => machine.limited(now_unix().saturating_sub(1)),
                // It worked, then it broke.
                3 => {
                    machine.works();
                    place.broke(claude_offline(), UNIT, times);
                }
                4 => place.broke(signed_out(), UNIT, times),
                _ => place.broke(claude_offline(), UNIT, times),
            }
        }
    }

    /// Everything at once, in many orders. Whoever waits must not wait for a session that
    /// nobody starts.
    #[tokio::test(start_paused = true)]
    async fn someone_always_gets_in_once_the_cause_is_gone() {
        for seed in 1..=300_u64 {
            let mut picks = Picks(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let machine = Machine::new(1);
            let away = Arc::new(AtomicBool::new(true));
            let mut sessions = JoinSet::new();
            for _ in 0..picks.below(6) {
                let own = Picks(picks.below(u64::MAX).max(1));
                sessions.spawn(session(machine.clone(), Arc::clone(&away), own));
            }
            // The host and the owner meanwhile.
            for _ in 0..picks.below(30) {
                match picks.below(6) {
                    0 => machine.signed_in(Some(signed_out()), None),
                    1 | 2 => machine.signed_in(None, None),
                    3 => machine.works(),
                    4 => machine.try_within(UNIT),
                    _ => machine.set_at_once(1 + u32::try_from(picks.below(4)).unwrap()),
                }
                picks.sleep(600).await;
            }
            // The projects close, whatever their sessions do right now.
            if picks.below(4) == 0 {
                sessions.abort_all();
            }
            away.store(false, Ordering::SeqCst);
            machine.signed_in(None, None);

            let all = async { while sessions.join_next().await.is_some() {} };
            let ended = tokio::time::timeout(Duration::from_secs(8 * 3600), all).await;
            assert!(
                ended.is_ok(),
                "seed {seed}: somebody waits for ever: {machine:?}"
            );
            // Also when the owner stopped all of them: a new issue gets in.
            tokio::time::sleep(UNIT * TRY_FOR).await;
            let coming = machine.expect_new();
            assert!(coming.is_some(), "seed {seed}: no room: {machine:?}");
            let place = tokio::time::timeout(UNIT, enter(&machine)).await;
            assert!(place.is_ok(), "seed {seed}: {machine:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fewer_places_let_running_sessions_finish() {
        let machine = Machine::new(2);
        let never = KillSignal::never();
        let first = machine.enter(&never, |_| {}).await.unwrap();
        let _second = machine.enter(&never, |_| {}).await.unwrap();
        machine.set_at_once(1);
        drop(first);
        assert!(!machine.has_room());
        machine.set_at_once(9);
        assert_eq!(machine.at_once(), MOST_AT_ONCE);
        assert!(machine.has_room());
    }

    #[test]
    fn what_claude_did_not_say_stays_as_it_was() {
        let machine = Machine::new(1);
        machine.used(Some(11.0), Some(49.0));
        machine.used(Some(12.0), None);
        let claude = machine.claude();
        assert_eq!((claude.five_hours, claude.week), (Some(12.0), Some(49.0)));
    }
}
