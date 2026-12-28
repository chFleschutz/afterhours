//! The [`Engine`] of the real app: it opens a repository's run log and starts its driver
//! ([`pipeline::start`]) on GitHub, `claude` and `git`. The [`Driver`] it gives is the
//! [`Handle`] with [`view`] in front of it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::sync::{mpsc, watch};
use tokio::task;
use tokio_stream::wrappers::ReceiverStream;

use crate::github::{self, GraphqlGithub};
use crate::model::{Act, ActError, ActErrorKind, Fix, Problem, ProblemKind};
use crate::pipeline::{self, DriverConfig, Handle};
use crate::project::{Driver, Engine, Setup, View, Views};
use crate::runner::ClaudeRunner;
use crate::state::DriverState;
use crate::store::{Store, TRANSCRIPTS_DIR};
use crate::tools::{self, Later};
use crate::view::{self, About};
use crate::worktree::{self, GitWorkspace};

/// How long a project may take to open. `gh` can hang.
const OPEN_WITHIN: Duration = Duration::from_secs(60);
/// The hard limit of one session, and of the owner's command in a new worktree.
const STEP_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// Works on GitHub, with the `claude` and `git` of this PC.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pipeline;

impl Engine for Pipeline {
    fn open(&self, setup: Setup) -> Later<'_, Result<Arc<dyn Driver>, Problem>> {
        Box::pin(async move {
            let repo = setup.repo.clone();
            match tokio::time::timeout(OPEN_WITHIN, open(setup)).await {
                Ok(Ok(project)) => Ok(Arc::new(project) as Arc<dyn Driver>),
                Ok(Err(error)) => {
                    tracing::warn!(project = repo, "cannot open it: {error:#}");
                    Err(why_not(&error))
                }
                Err(_) => Err(storage("The project does not open.".to_owned())),
            }
        })
    }
}

async fn open(setup: Setup) -> anyhow::Result<OpenProject> {
    let github = GraphqlGithub::connect(&setup.repo).await?;
    let store = open_store(setup.data.clone()).await?;
    let logs = setup.data.join(TRANSCRIPTS_DIR);
    // Before anything asks git to add one.
    if let Err(error) = worktree::mend(&setup.checkout).await {
        tracing::warn!(
            project = setup.repo,
            "cannot repair the worktrees: {error:#}"
        );
    }
    let workspace = GitWorkspace {
        checkout: setup.checkout,
        settings: setup.settings.clone(),
        git_bash: setup.git_bash,
        timeout: STEP_TIMEOUT,
        logs,
        changing: Arc::default(),
    };
    let config = DriverConfig {
        project: setup.repo.clone(),
        owner: setup.login.clone(),
        interval: Duration::from_secs(30),
        slow_interval: Duration::from_secs(2 * 60),
        idle_interval: Duration::from_secs(60 * 60),
        step_timeout: STEP_TIMEOUT,
        plugin_dir: setup.plugin,
        data_dir: setup.data.clone(),
        no_checks_grace: Duration::from_secs(10 * 60),
        changes_within: Duration::from_secs(30),
        claude_again: Duration::from_secs(60),
        settings: setup.settings,
    };
    let handle = pipeline::start(
        store,
        Arc::new(github),
        Arc::new(ClaudeRunner::default()),
        Arc::new(workspace),
        setup.machine,
        config,
    )
    .await?;
    Ok(OpenProject {
        handle,
        repo: setup.repo,
        owner: setup.login,
        data: setup.data,
        left_at: setup.left_at,
    })
}

async fn open_store(data: PathBuf) -> anyhow::Result<Store> {
    task::spawn_blocking(move || Store::open_data_dir(&data))
        .await
        .context("the run log broke")?
}

/// What keeps the project from opening, as the owner reads it.
fn why_not(error: &anyhow::Error) -> Problem {
    if github::is_offline(error) {
        return tools::github_offline();
    }
    storage(format!("The project cannot be opened: {error:#}."))
}

fn storage(text: String) -> Problem {
    Problem {
        kind: ProblemKind::Storage,
        text,
        fix: Some(Fix::Retry),
    }
}

/// A repository whose driver runs.
struct OpenProject {
    handle: Handle,
    repo: String,
    owner: String,
    data: PathBuf,
    left_at: watch::Receiver<Option<u64>>,
}

impl Driver for OpenProject {
    fn views(&self) -> Views {
        let (views, seen) = mpsc::channel(1);
        let state = self.handle.subscribe();
        let (repo, owner) = (self.repo.clone(), self.owner.clone());
        tokio::spawn(show(state, self.left_at.clone(), views, repo, owner));
        Box::pin(ReceiverStream::new(seen))
    }

    fn act(&self, act: Act) -> Later<'_, Result<(), ActError>> {
        Box::pin(self.handle.act(act))
    }

    fn focused(&self, focused: bool) {
        self.handle.focused(focused);
    }

    fn worktree(&self, issue: u64) -> Option<PathBuf> {
        view::worktree(&self.handle.subscribe().borrow(), issue)
    }

    fn close(&self) -> Later<'_, ()> {
        Box::pin(self.handle.close())
    }

    fn close_paused(&self) -> Later<'_, Result<(), ActError>> {
        Box::pin(async {
            self.handle.close().await;
            let paused = async {
                let mut store = open_store(self.data.clone()).await?;
                task::spawn_blocking(move || store.pause()).await?
            };
            paused.await.map_err(|error: anyhow::Error| ActError {
                kind: ActErrorKind::Storage,
                text: format!("The project's run log cannot be written: {error:#}."),
            })
        })
    }
}

/// Sends the view now and after every change, until the driver has ended or nobody looks. It is
/// made when there is somebody to take it, so whoever is late misses only what is out of date.
async fn show(
    mut state: watch::Receiver<DriverState>,
    mut left_at: watch::Receiver<Option<u64>>,
    views: mpsc::Sender<View>,
    repo: String,
    owner: String,
) {
    while let Ok(place) = views.reserve().await {
        let left = *left_at.borrow_and_update();
        place.send(view_of(&state.borrow_and_update(), &repo, &owner, left));
        tokio::select! {
            changed = state.changed() => if changed.is_err() {
                return;
            },
            // Without a sender it stays as it is, and the state alone counts.
            Ok(()) = left_at.changed() => {}
            () = views.closed() => return,
        }
    }
}

fn view_of(state: &DriverState, repo: &str, owner: &str, left_at: Option<u64>) -> View {
    let about = About {
        repo,
        owner,
        left_at,
    };
    let project = view::project(state, &about);
    View {
        turns: view::turns(state, &project),
        working: view::working(state, &project),
        project,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tokio_stream::StreamExt;

    use super::*;
    use crate::github::CiStatus;
    use crate::github::fake::{self, FakeGithub};
    use crate::machine::Machine;
    use crate::model::{Activity, ProjectSettings};
    use crate::runner::fake::{FakeRunner, Script};
    use crate::worktree::fake::FakeWorkspace;

    const PATIENCE: Duration = Duration::from_secs(10);

    /// A project with one issue in milestone M1, whose sessions work until they are stopped.
    async fn project(data: &Path) -> OpenProject {
        project_on(data, github()).await
    }

    fn github() -> Arc<FakeGithub> {
        let github = FakeGithub::with("M1", vec![fake::issue(1, "me")]);
        github.run_checks(Some(CiStatus::Success));
        Arc::new(github)
    }

    async fn project_on(data: &Path, github: Arc<FakeGithub>) -> OpenProject {
        let workspace = FakeWorkspace::new(data.join("worktrees"));
        project_in(data, github, Arc::new(workspace)).await
    }

    async fn project_in(
        data: &Path,
        github: Arc<FakeGithub>,
        workspace: Arc<FakeWorkspace>,
    ) -> OpenProject {
        let runner = FakeRunner::answering(|_| Script::UntilKilled {
            session_id: "s".to_owned(),
        });
        let moment = Duration::from_millis(20);
        let config = DriverConfig {
            project: "o/r".to_owned(),
            owner: "me".to_owned(),
            interval: moment,
            slow_interval: moment,
            idle_interval: moment,
            step_timeout: PATIENCE,
            plugin_dir: PathBuf::from("plugin"),
            data_dir: data.to_owned(),
            no_checks_grace: moment,
            changes_within: PATIENCE,
            claude_again: moment,
            settings: watch::Sender::new(ProjectSettings::default()).subscribe(),
        };
        let handle = pipeline::start(
            open_store(data.to_owned()).await.unwrap(),
            github,
            Arc::new(runner),
            workspace,
            Machine::new(1),
            config,
        );
        OpenProject {
            handle: handle.await.unwrap(),
            repo: "o/r".to_owned(),
            owner: "me".to_owned(),
            data: data.to_owned(),
            left_at: watch::Sender::new(None).subscribe(),
        }
    }

    async fn until(views: &mut Views, mut there: impl FnMut(&View) -> bool) -> View {
        let found = async {
            while let Some(view) = views.next().await {
                if there(&view) {
                    return view;
                }
            }
            panic!("the views ended");
        };
        tokio::time::timeout(PATIENCE, found).await.expect("a view")
    }

    fn run() -> Act {
        Act::Run {
            milestone: "M1".to_owned(),
            anyway: false,
        }
    }

    #[tokio::test]
    async fn the_views_follow_the_driver_and_end_with_it() {
        let data = tempfile::tempdir().unwrap();
        let project = project(data.path()).await;
        let mut views = project.views();
        let first = until(&mut views, |view| !view.project.milestones.is_empty()).await;
        assert_eq!(first.project.activity, Activity::Off);
        project.act(run()).await.unwrap();
        let works = until(&mut views, |view| !view.working.is_empty()).await;
        assert_eq!(works.project.activity, Activity::Working);
        let ready = until(&mut views, |_| project.worktree(1).is_some());
        ready.await;
        project.close().await;
        let rest = async { while views.next().await.is_some() {} };
        tokio::time::timeout(PATIENCE, rest).await.expect("an end");
    }

    #[tokio::test]
    async fn the_views_end_when_a_part_of_the_driver_breaks() {
        let data = tempfile::tempdir().unwrap();
        let workspace = Arc::new(FakeWorkspace::new(data.path().join("worktrees")));
        let project = project_in(data.path(), github(), Arc::clone(&workspace)).await;
        let mut views = project.views();
        until(&mut views, |view| !view.project.milestones.is_empty()).await;
        // The worker asks for space before it starts an issue.
        workspace.break_it();
        project.act(run()).await.unwrap();
        let rest = async { while views.next().await.is_some() {} };
        tokio::time::timeout(PATIENCE, rest).await.expect("an end");
        project.close().await;
    }

    #[tokio::test]
    async fn a_project_closed_paused_is_paused_when_it_opens_again_and_goes_on_at_resume() {
        let data = tempfile::tempdir().unwrap();
        // The milestone's branch, which the first one makes, is there for the second.
        let github = github();
        let first = project_on(data.path(), Arc::clone(&github)).await;
        let mut views = first.views();
        first.act(run()).await.unwrap();
        until(&mut views, |view| !view.working.is_empty()).await;
        first.close_paused().await.unwrap();

        let again = project_on(data.path(), github).await;
        let mut views = again.views();
        let view = until(&mut views, |view| !view.project.milestones.is_empty()).await;
        assert_eq!(view.project.activity, Activity::Paused);
        assert!(view.working.is_empty(), "{:?}", view.working);
        again.act(Act::ResumeProject).await.unwrap();
        until(&mut views, |view| !view.working.is_empty()).await;
        again.close().await;
    }

    #[test]
    fn a_project_that_does_not_open_says_why() {
        let problem = why_not(&anyhow::anyhow!("the run log is from a newer afterhours"));
        assert_eq!(problem.kind, ProblemKind::Storage);
        assert!(
            problem.text.ends_with("from a newer afterhours."),
            "{}",
            problem.text
        );
        assert_eq!(problem.fix, Some(Fix::Retry));
    }
}
