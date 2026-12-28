//! The whole app on invented projects: `cargo run --example demo`. The window, the tray, the host
//! and the page are the real ones; GitHub, `claude` and git are not there, so nothing is spent
//! and nothing is written outside its own data folder. `scripts/smoke.mjs` drives it.
//!
//! The data is in `AFTERHOURS_HOME`, else in `afterhours-demo` in the temporary folder; without
//! an `app.json` it begins anew with two projects. Every folder is a project here, unless its
//! name begins with `plain`. A file `gh-signed-out` or `claude-signed-out` in the data folder
//! has that program signed out; the button in the window signs in again after two seconds. With a
//! file `slow-end` each driver takes three seconds to end.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afterhours::app::{self, Base};
use afterhours::clock::now_unix;
use afterhours::folder::{self, Folder};
use afterhours::home::{AppFile, Home, ROOT_VARIABLE, SavedProject};
use afterhours::model::*;
use afterhours::project::{Driver, Engine, Setup, View, Views, rejected};
use afterhours::tools::{Account, Later, SignIn, Tools, claude_signed_out, github_signed_out};
use afterhours::transcript;
use serde_json::json;
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio_stream::wrappers::WatchStream;

/// What happens every second.
const BEAT: Duration = Duration::from_secs(1);
/// So many beats a step takes.
const BEATS: usize = 12;

fn main() -> ExitCode {
    if std::env::var_os(ROOT_VARIABLE).is_none() {
        // SAFETY: nothing else runs yet.
        unsafe { std::env::set_var(ROOT_VARIABLE, std::env::temp_dir().join("afterhours-demo")) };
    }
    app::main(|home| {
        first_projects(home)?;
        Ok(Base {
            tools: Arc::new(DemoTools {
                root: home.root().to_owned(),
            }),
            engine: Arc::new(DemoEngine),
        })
    })
}

fn first_projects(home: &Home) -> anyhow::Result<()> {
    if home.root().join("app.json").exists() {
        return Ok(());
    }
    let mut projects = Vec::new();
    for name in ["aegis-engine", "website"] {
        let folder = home.root().join("checkouts").join(name);
        fs::create_dir_all(&folder)?;
        projects.push(SavedProject {
            folder,
            repo: Some(repo_of(name)),
            ..SavedProject::default()
        });
    }
    home.save(&AppFile {
        projects,
        ..AppFile::default()
    })
}

fn repo_of(name: &str) -> String {
    format!("Demo/{}", name.replace(' ', "-"))
}

// The PC.

struct DemoTools {
    root: PathBuf,
}

impl DemoTools {
    fn mark(&self, account: Account) -> PathBuf {
        self.root.join(match account {
            Account::Github => "gh-signed-out",
            Account::Claude => "claude-signed-out",
        })
    }
}

impl Tools for DemoTools {
    fn github(&self) -> Later<'_, Result<String, Problem>> {
        let out = self.mark(Account::Github).exists();
        Box::pin(async move {
            // As long as the real one takes.
            tokio::time::sleep(Duration::from_millis(400)).await;
            if out {
                Err(github_signed_out())
            } else {
                Ok("demo".to_owned())
            }
        })
    }

    fn claude(&self) -> Later<'_, SignIn> {
        let problem = self.mark(Account::Claude).exists().then(claude_signed_out);
        Box::pin(async {
            SignIn {
                problem,
                ends: None,
            }
        })
    }

    fn sign_in(&self, account: Account) -> Later<'_, anyhow::Result<()>> {
        let mark = self.mark(account);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = fs::remove_file(mark);
        });
        Box::pin(async { Ok(()) })
    }

    fn folder<'a>(&'a self, folder: &'a Path) -> Later<'a, Folder> {
        let name = folder.file_name().unwrap_or_default().to_string_lossy();
        let repo = if !folder.is_dir() {
            Err(folder::gone(folder))
        } else if name.starts_with("plain") {
            Err(Problem {
                kind: ProblemKind::NotARepository,
                text: format!("{} is not in a git repository", folder.display()),
                fix: Some(Fix::ChooseFolder),
            })
        } else {
            Ok(repo_of(&name))
        };
        let path = folder.to_owned();
        Box::pin(async { Folder { path, repo } })
    }

    fn place<'a>(&'a self, checkout: &'a Path) -> Later<'a, Option<Problem>> {
        let gone = (!checkout.is_dir()).then(|| folder::gone(checkout));
        Box::pin(async { gone })
    }

    fn git_bash(&self) -> Result<PathBuf, Problem> {
        Ok("bash.exe".into())
    }

    fn show<'a>(&'a self, folder: &'a Path, editor: bool) -> Later<'a, anyhow::Result<()>> {
        tracing::info!("would show {} (in VS Code: {editor})", folder.display());
        Box::pin(async { Ok(()) })
    }
}

// The driver.

struct DemoEngine;

impl Engine for DemoEngine {
    fn open(&self, setup: Setup) -> Later<'_, Result<Arc<dyn Driver>, Problem>> {
        Box::pin(async move {
            fs::create_dir_all(&setup.data).map_err(|error| Problem {
                kind: ProblemKind::Storage,
                text: format!("Cannot write the run log: {error}"),
                fix: Some(Fix::Retry),
            })?;
            let log = setup.data.join("demo.json");
            let stored = fs::read(&log).ok();
            let project = stored.and_then(|log| serde_json::from_slice(&log).ok());
            let play = Arc::new(Play {
                project: watch::Sender::new(project.unwrap_or_else(|| invented(&setup.repo))),
                beats: Mutex::default(),
                setup,
                log,
            });
            let beating = tokio::spawn({
                let play = Arc::clone(&play);
                async move {
                    loop {
                        tokio::time::sleep(BEAT).await;
                        play.beat();
                    }
                }
            });
            Ok(Arc::new(DemoDriver {
                play,
                beating: beating.abort_handle(),
            }) as Arc<dyn Driver>)
        })
    }
}

struct DemoDriver {
    play: Arc<Play>,
    beating: AbortHandle,
}

impl Driver for DemoDriver {
    fn views(&self) -> Views {
        use tokio_stream::StreamExt as _;
        Box::pin(WatchStream::new(self.play.project.subscribe()).map(view))
    }

    fn act(&self, act: Act) -> Later<'_, Result<(), ActError>> {
        Box::pin(async move {
            tracing::info!(repo = self.play.setup.repo, "act {act:?}");
            self.play.act(act)
        })
    }

    fn focused(&self, focused: bool) {
        tracing::info!(repo = self.play.setup.repo, focused);
    }

    fn worktree(&self, issue: u64) -> Option<PathBuf> {
        Some(self.play.setup.checkout.join(format!("{issue}")))
    }

    fn close(&self) -> Later<'_, ()> {
        Box::pin(async {
            self.beating.abort();
            if self.play.setup.data.join("../../slow-end").exists() {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            self.play.save();
            tracing::info!(repo = self.play.setup.repo, "driver closed");
        })
    }

    fn close_paused(&self) -> Later<'_, Result<(), ActError>> {
        Box::pin(async {
            self.play.project.send_modify(|project| {
                project.activity = Activity::Paused;
                for row in rows(project).filter(|row| row.status == Status::Working) {
                    end(row, StepOutcome::Killed);
                    row.status = Status::Next;
                }
            });
            self.close().await;
            Ok(())
        })
    }
}

/// What a project plays: its rows are the truth, and [`view`] makes the rest from them.
struct Play {
    setup: Setup,
    log: PathBuf,
    project: watch::Sender<Project>,
    /// How far the step of each working issue is.
    beats: Mutex<HashMap<u64, usize>>,
}

impl Play {
    fn save(&self) {
        let json = serde_json::to_vec(&*self.project.borrow()).expect("a project is JSON");
        if let Err(error) = fs::write(&self.log, json) {
            tracing::warn!("cannot write {}: {error}", self.log.display());
        }
    }

    fn act(&self, act: Act) -> Result<(), ActError> {
        let mut answer = Ok(());
        self.project
            .send_modify(|project| answer = self.carry_out(project, act));
        self.save();
        answer
    }

    fn carry_out(&self, project: &mut Project, act: Act) -> Result<(), ActError> {
        let gone = || rejected("It is not there any more.");
        match act {
            Act::Run { milestone, .. } => {
                find(project, &milestone).ok_or_else(gone)?.phase = Phase::Working;
                project.activity = Activity::Working;
            }
            Act::Pause { milestone } => {
                find(project, &milestone).ok_or_else(gone)?.phase = Phase::Off;
            }
            // What runs comes to its end first.
            Act::PauseProject => project.activity = Activity::Pausing,
            Act::ResumeProject => project.activity = Activity::Working,
            Act::RunIssue { issue } | Act::Continue { issue, .. } => {
                let row = row_of(project, issue).ok_or_else(gone)?;
                row.question = None;
                self.begin(row, Step::Implement);
                project.activity = Activity::Working;
            }
            Act::Ask { issue, text } => {
                let row = row_of(project, issue).ok_or_else(gone)?;
                let file = row
                    .steps
                    .iter()
                    .rev()
                    .find_map(|step| step.transcript.clone());
                let file = file.ok_or_else(|| rejected("It has no session yet."))?;
                self.write(
                    issue,
                    &file,
                    &json!({"type": transcript::OWNER, "text": text}),
                );
                self.say(issue, &file, "Yes. That is what I am doing now.");
            }
            Act::Stop { issue } => {
                let row = row_of(project, issue).ok_or_else(gone)?;
                end(row, StepOutcome::Killed);
                row.status = Status::Stopped;
            }
            Act::Merge { pr, head, anyway } => merge(project, pr, &head, anyway)?,
            Act::LandAnyway { issue } => {
                row_of(project, issue).ok_or_else(gone)?.status = Status::Landed;
            }
            Act::Take { issue } => {
                row_of(project, issue).ok_or_else(gone)?.status = Status::Idle;
            }
            Act::Dismiss {
                subject: Subject::Issue(issue),
                ..
            } => row_of(project, issue).ok_or_else(gone)?.status = Status::Stopped,
            Act::Discard { milestone } => project.milestones.retain(|m| m.title != milestone),
            Act::Refresh => project.read_at = Some(now_unix()),
            Act::Dismiss { .. } | Act::OpenTerminal { .. } => {}
            Act::StopNow | Act::OpenWorktree { .. } | Act::Settings { .. } | Act::Fix { .. } => {
                unreachable!("the host does these itself")
            }
        }
        Ok(())
    }

    fn begin(&self, row: &mut IssueRow, step: Step) {
        let attempt = 1 + row.steps.iter().filter(|one| one.step == step).count() as u32;
        let file = (step != Step::Ci).then(|| transcript::name(step, attempt));
        row.steps.push(StepView {
            step,
            attempt,
            started_at: now_unix(),
            ended_at: None,
            outcome: None,
            transcript: file,
            note: None,
        });
        row.status = Status::Working;
        row.step = Some(step);
        row.reason = None;
        row.since = Some(now_unix());
        self.beats.lock().unwrap().insert(row.number, 0);
    }

    fn write(&self, issue: u64, file: &str, line: &serde_json::Value) {
        let path = transcript::path(&self.setup.data, issue, file);
        let write = || {
            fs::create_dir_all(path.parent().expect("it is in a folder"))?;
            let mut file = fs::File::options().create(true).append(true).open(&path)?;
            writeln!(file, "{line}")
        };
        if let Err(error) = write() {
            tracing::warn!("cannot write {}: {error}", path.display());
        }
    }

    fn say(&self, issue: u64, file: &str, text: &str) {
        let content = json!([{"type": "text", "text": text}]);
        let line = json!({"type": "assistant", "message": {"content": content}});
        self.write(issue, file, &line);
    }

    /// One second of work.
    fn beat(&self) {
        self.project.send_if_modified(|project| {
            if !matches!(project.activity, Activity::Working | Activity::Pausing) {
                return false;
            }
            let mut on = 0;
            for row in rows(project).filter(|row| row.status == Status::Working) {
                on += 1;
                self.work(row);
            }
            if project.activity == Activity::Pausing {
                if on == 0 {
                    project.activity = Activity::Paused;
                }
                return true;
            }
            let room = usize::try_from(self.setup.machine.at_once()).unwrap_or(1);
            let working = |milestone: &&mut Milestone| milestone.phase == Phase::Working;
            for milestone in project.milestones.iter_mut().filter(working) {
                for row in &mut milestone.issues {
                    let ready = matches!(row.status, Status::Next | Status::Idle);
                    if ready && on < room {
                        on += 1;
                        self.begin(row, Step::Implement);
                    }
                }
            }
            true
        });
    }

    fn work(&self, row: &mut IssueRow) {
        let beat = {
            let mut beats = self.beats.lock().unwrap();
            let beat = beats.entry(row.number).or_default();
            *beat += 1;
            *beat
        };
        let step = row.step.unwrap_or(Step::Implement);
        if let Some(file) = row.steps.last().and_then(|step| step.transcript.clone()) {
            if beat % 4 == 1 {
                self.say(row.number, &file, SAYS[(beat / 4) % SAYS.len()]);
            } else {
                let (name, input) = tool(beat);
                let content = json!([{"type": "tool_use", "name": name, "input": input}]);
                let line = json!({"type": "assistant", "message": {"content": content}});
                self.write(row.number, &file, &line);
            }
        }
        if beat < BEATS {
            return;
        }
        end(row, StepOutcome::Done);
        match step {
            Step::Implement => self.begin(row, Step::Review),
            Step::Review => self.begin(row, Step::Ci),
            Step::Ci | Step::Finish | Step::Gate => {
                row.pr = Some(pull_request(row.number + 100, Checks::Passed));
                row.status = Status::Landed;
            }
        }
    }
}

const SAYS: [&str; 3] = [
    "I read the issue and the code around it first.",
    "The rule belongs into the **pure part**, so it can be tested without a scene.",
    "All tests pass. I look over the change once more.",
];

fn tool(beat: usize) -> (&'static str, serde_json::Value) {
    match beat % 4 {
        2 => ("Read", json!({"file_path": "src/physics/forces.cppm"})),
        3 => ("Edit", json!({"file_path": "src/physics/forces.cppm"})),
        _ => ("Bash", json!({"command": "ctest --preset debug"})),
    }
}

fn end(row: &mut IssueRow, outcome: StepOutcome) {
    if let Some(step) = row.steps.last_mut().filter(|step| step.ended_at.is_none()) {
        step.ended_at = Some(now_unix());
        step.outcome = Some(outcome);
    }
    row.step = None;
    row.since = Some(now_unix());
}

fn merge(project: &mut Project, pr: u64, head: &str, anyway: bool) -> Result<(), ActError> {
    let own = |found: &Option<Pr>| found.as_ref().is_some_and(|found| found.number == pr);
    let milestones = project.milestones.iter().map(|milestone| &milestone.pr);
    let all = milestones.chain(project.loose.iter().map(|row| &row.pr));
    let found = all.flatten().find(|found| found.number == pr);
    let found = found.ok_or_else(|| rejected("This pull request is not open any more."))?;
    if found.head != head {
        return Err(rejected("It changed since you looked. Look at it again."));
    }
    if found.checks != Checks::Passed && !anyway {
        return Err(ActError {
            kind: ActErrorKind::Confirm,
            text: "This repository runs no checks, so only the review has tested it.".into(),
        });
    }
    project.milestones.retain(|milestone| !own(&milestone.pr));
    project.loose.retain(|row| !own(&row.pr));
    Ok(())
}

fn find<'a>(project: &'a mut Project, title: &str) -> Option<&'a mut Milestone> {
    let mut milestones = project.milestones.iter_mut();
    milestones.find(|milestone| milestone.title == title)
}

fn rows(project: &mut Project) -> impl Iterator<Item = &mut IssueRow> {
    let milestones = project.milestones.iter_mut();
    let rows = milestones.flat_map(|one| one.issues.iter_mut().chain(&mut one.own));
    rows.chain(&mut project.loose)
}

fn row_of(project: &mut Project, issue: u64) -> Option<&mut IssueRow> {
    rows(project).find(|row| row.number == issue)
}

// What the window shows of it.

fn view(mut project: Project) -> View {
    let mut turns = Vec::new();
    let mut working = Vec::new();
    for milestone in &mut project.milestones {
        let subject = Subject::Milestone(milestone.title.clone());
        let count = |is: &[Status]| {
            let is = |row: &&IssueRow| is.contains(&row.status);
            u32::try_from(milestone.issues.iter().filter(is).count()).unwrap_or(u32::MAX)
        };
        milestone.total = u32::try_from(milestone.issues.len()).unwrap_or(u32::MAX);
        milestone.landed = count(&[Status::Landed]);
        milestone.can_run = count(&[Status::Next, Status::Waiting, Status::Idle]);
        milestone.need_decision = count(&[Status::Decision]);
        milestone.actions = match milestone.phase {
            Phase::Off => vec![Action::Run],
            Phase::Ready => vec![Action::Merge, Action::RequestChanges, Action::Discard],
            Phase::Working | Phase::Pausing | Phase::Finishing => vec![Action::Pause],
            Phase::Merged => Vec::new(),
        };
        if milestone.phase == Phase::Ready {
            let since = milestone.history.last().map_or(0, |moment| moment.at);
            turns.push(turn(subject, TurnKind::Merge, &milestone.name, since));
        }
    }
    for row in rows(&mut project) {
        row.actions = match row.status {
            Status::Working => vec![Action::Tell, Action::Stop, Action::OpenWorktree],
            Status::Question | Status::Failed => {
                vec![
                    Action::Continue,
                    Action::Ask,
                    Action::Dismiss,
                    Action::OpenTerminal,
                ]
            }
            Status::Look => vec![Action::Continue, Action::Ask, Action::LandAnyway],
            Status::Ready => vec![Action::Merge, Action::RequestChanges],
            Status::Stopped => vec![Action::Continue],
            Status::Decision => vec![Action::Decide],
            Status::Idle => vec![Action::Run],
            Status::Skipped => vec![Action::Take],
            Status::Next | Status::Waiting | Status::Landed => Vec::new(),
        };
        let subject = Subject::Issue(row.number);
        let kind = match row.status {
            Status::Question => TurnKind::Question,
            Status::Failed => TurnKind::Failed,
            Status::Look => TurnKind::Look,
            Status::Ready => TurnKind::Merge,
            Status::Working => {
                working.push(Work {
                    project: String::new(),
                    subject,
                    title: row.title.clone(),
                    step: row.step.unwrap_or(Step::Implement),
                    since: row.since.unwrap_or(0),
                    now: Some(match row.step {
                        Some(Step::Ci) => "Waits for CI".to_owned(),
                        _ => "Edit forces.cppm".to_owned(),
                    }),
                });
                continue;
            }
            _ => continue,
        };
        turns.push(turn(subject, kind, &row.title, row.since.unwrap_or(0)));
    }
    View {
        project,
        turns,
        working,
    }
}

fn turn(subject: Subject, kind: TurnKind, title: &str, since: u64) -> Turn {
    Turn {
        project: String::new(),
        subject,
        kind,
        title: title.to_owned(),
        reason: None,
        since,
    }
}

// The inventions.

fn invented(repo: &str) -> Project {
    let mut project = Project {
        repo: Some(repo.to_owned()),
        name: repo.rsplit('/').next().unwrap_or(repo).to_owned(),
        default_branch: "main".into(),
        read_at: Some(now_unix()),
        ..Project::default()
    };
    match project.name.as_str() {
        "aegis-engine" => project.milestones = engine_milestones(),
        "website" => {
            let mut ready = row(5, "Give the thesis a page of its own", Status::Ready);
            ready.pr = Some(pull_request(31, Checks::None));
            project.loose = vec![ready, row(6, "Say which browsers work", Status::Idle)];
        }
        _ => {
            project.loose = vec![
                row(3, "Write the first page of the manual", Status::Idle),
                row(4, "Say where the settings are", Status::Decision),
            ];
        }
    }
    project
}

fn engine_milestones() -> Vec<Milestone> {
    let mut asks = row(
        1046,
        "Climb slopes and slide down steep ones",
        Status::Question,
    );
    asks.question = Some(
        "The issue wants a **limit of 45 degrees**, but `queries.cppm` uses 50 for the AI.\n\n\
         1. Use 45 for both. I would do this.\n2. Keep two limits."
            .into(),
    );
    let mut waits = row(1044, "Keep the feet on moving platforms", Status::Waiting);
    waits.reason = Some("Waits for #1046, same area".into());
    let mut landed = row(1043, "Push objects with a capsule", Status::Landed);
    landed.pr = Some(pull_request(1101, Checks::Passed));
    let characters = Milestone {
        issues: vec![
            row(1048, "Move a capsule along walls", Status::Next),
            asks,
            waits,
            row(1049, "Jump off a wall", Status::Next),
            landed,
        ],
        ..milestone("M56", "Characters move like a player", Phase::Off)
    };
    let mut done = row(1021, "Draw shadows of glass", Status::Landed);
    done.pr = Some(pull_request(1090, Checks::Passed));
    let glass = Milestone {
        issues: vec![done],
        pr: Some(pull_request(1099, Checks::Passed)),
        history: vec![Moment {
            at: now_unix() - 3 * 3600,
            kind: MomentKind::Ready,
            issue: None,
            size: None,
        }],
        ..milestone("M53", "Glass looks like glass", Phase::Ready)
    };
    vec![glass, characters]
}

fn milestone(code: &str, name: &str, phase: Phase) -> Milestone {
    Milestone {
        title: format!("{code}: {name}"),
        code: Some(code.into()),
        name: name.into(),
        url: "https://github.com/demo/demo/milestones".into(),
        phase,
        issues: Vec::new(),
        total: 0,
        landed: 0,
        can_run: 0,
        need_decision: 0,
        yours: 0,
        pr: None,
        own: None,
        refused: None,
        actions: Vec::new(),
        history: Vec::new(),
    }
}

fn row(number: u64, title: &str, status: Status) -> IssueRow {
    IssueRow {
        number,
        title: title.into(),
        url: format!("https://github.com/demo/demo/issues/{number}"),
        status,
        reason: None,
        question: None,
        since: Some(now_unix() - 20 * 60),
        step: None,
        pr: None,
        steps: Vec::new(),
        actions: Vec::new(),
        talk: None,
    }
}

fn pull_request(number: u64, checks: Checks) -> Pr {
    Pr {
        number,
        url: format!("https://github.com/demo/demo/pull/{number}"),
        head: format!("{number:040x}"),
        into: "main".into(),
        draft: false,
        checks,
        conflicts: false,
        files: 9,
        added: 412,
        removed: 37,
        open_threads: 0,
        resolved_threads: 2,
        findings: Vec::new(),
        before_merging: Vec::new(),
        summary: Some("Adds what the issues ask for, with a **test** for each rule.".into()),
        decided: vec![Decision {
            issue: None,
            text: "The limit is a constant and no setting.".into(),
            undo: Some("`MAX_SLOPE` in `queries.cppm`".into()),
        }],
        changed_checks: Vec::new(),
        try_it: Some("Start the sample `character` and walk up the ramp.".into()),
    }
}
