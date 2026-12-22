//! The daemon's HTTP API, its live event stream and the embedded dashboard files.
//!
//! The CLI and the dashboard use the same routes:
//!
//! | Route              | Does                                                    |
//! |--------------------|---------------------------------------------------------|
//! | `GET /api/state`   | The current [`DashboardState`] as JSON                  |
//! | `GET /api/events`  | Server-Sent Events: the full state on every change, and a `ping` event every 15 seconds |
//! | `POST /api/start`  | Runs the pipeline on its queue ([`StartRequest`] body), with the named milestone queued first when it is not yet |
//! | `POST /api/pause`  | Lets the running issues finish, then waits              |
//! | `POST /api/stop`   | Kills every running session now; with a [`StopRequest`] body only that issue's, and the others go on |
//! | `POST /api/queue/add`, `/remove` | Puts a milestone at the end of the queue or takes it off ([`QueueRequest`] body) |
//! | `POST /api/queue/move` | Puts a queued milestone at another place ([`MoveRequest`] body) |
//! | `POST /api/parallel` | How many issues run at once ([`ParallelRequest`] body) |
//! | `POST /api/refresh` | Reads the queued milestones from GitHub now            |
//! | `POST /api/issues/{issue}/hand-back` | Gives an issue back to the driver: unassigns the owner and removes `needs-design` |
//! | `POST /api/issues/{issue}/reply` | The same with the owner's message for the session that goes on ([`ReplyRequest`] body) |
//! | `POST /api/issues/{issue}/talk` | Gives the owner's message to the issue's session without handing it back: one that runs reads it at its next step, any other answers it now ([`ReplyRequest`] body) |
//! | `POST /api/issues/{issue}/terminal` | Opens the issue's session in a terminal window on this PC |
//! | `POST /api/issues/{issue}/dismiss` | Takes an item off "needs you" ([`DismissRequest`] body) |
//! | `GET /api/milestones` | The repository's open milestones ([`MilestoneInfo`])  |
//! | `GET /api/project` | The repository and the daemon's version ([`ProjectInfo`]) |
//! | `GET /api/steps`   | The newest steps from the run log ([`StepEntry`]), newest first; `?issue=7` for one issue, `?limit=20` (at most 200) |
//! | `GET /api/transcripts/{issue}/{file}` | A session transcript (`implement-1.jsonl`) as text |
//! | `GET /api/transcripts/{issue}/{file}/entries` | The same as readable entries ([`TranscriptPage`]); `?after=<next>` for what was written since |
//!
//! Commands answer 204 when applied, 409 with the reason when rejected, 500 when the run
//! log cannot record them, 502 when GitHub did not take the write. A request for a host name
//! that is not the daemon's, and a POST from another site's page, are refused.

use std::net::IpAddr;
use std::path::{self, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post},
};
use rust_embed::RustEmbed;
use serde::Deserialize;
use tokio::time::{Instant, interval_at};
use tokio_stream::{
    Stream, StreamExt,
    wrappers::{IntervalStream, WatchStream},
};

use crate::model::{
    DashboardState, DismissRequest, MAX_PARALLEL, MilestoneInfo, MoveRequest, ParallelRequest,
    ProjectInfo, QueueRequest, ReplyRequest, StartRequest, StepEntry, StepOutcome, StopRequest,
};
use crate::pipeline::{self, Command, CommandError, Handle};
use crate::store::{Outcome, StepRecord};
use crate::transcript;

/// How many steps `GET /api/steps` lists without `limit`, and at most.
pub const DEFAULT_STEPS: u32 = 20;
const MAX_STEPS: u32 = 200;
/// How often the event stream says that it is alive, so a page notices a dead connection.
const PING: Duration = Duration::from_secs(15);

/// The built dashboard (`npm run build` in `web/`). In debug builds rust-embed reads the
/// folder from disk; release builds embed it in the executable.
#[derive(RustEmbed)]
#[folder = "web/dist/"]
#[allow_missing = true]
struct WebAssets;

/// All routes, bound to the driver of `repo`; transcripts are read from `transcripts`.
/// `dashboard_url` is where the owner opens the dashboard, when that is not a name the
/// daemon knows by itself (see [`known_host`]).
pub fn router(
    driver: Handle,
    transcripts: PathBuf,
    repo: &str,
    dashboard_url: Option<&str>,
) -> Router {
    let own_host: Option<Arc<str>> = dashboard_url
        .and_then(|url| url.parse::<Uri>().ok())
        .and_then(|url| url.host().map(Arc::from));
    let project = ProjectInfo {
        repo: repo.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        max_parallel: MAX_PARALLEL,
    };
    Router::new()
        .route("/api/state", get(state))
        .route("/api/events", get(events))
        .route("/api/start", post(start))
        .route("/api/pause", post(pause))
        .route("/api/stop", post(stop))
        .route("/api/queue/add", post(queue_add))
        .route("/api/queue/remove", post(queue_remove))
        .route("/api/queue/move", post(queue_move))
        .route("/api/parallel", post(parallel))
        .route("/api/refresh", post(refresh))
        .route("/api/issues/{issue}/hand-back", post(hand_back))
        .route("/api/issues/{issue}/reply", post(reply))
        .route("/api/issues/{issue}/talk", post(talk))
        .route("/api/issues/{issue}/terminal", post(terminal))
        .route("/api/issues/{issue}/dismiss", post(dismiss))
        .route("/api/milestones", get(milestones))
        .with_state(driver.clone())
        .route(
            "/api/steps",
            get(steps).with_state((driver, transcripts.clone())),
        )
        .route(
            "/api/transcripts/{issue}/{file}",
            get(transcript).with_state(transcripts.clone()),
        )
        .route(
            "/api/transcripts/{issue}/{file}/entries",
            get(transcript_entries).with_state(transcripts),
        )
        .route("/api/project", get(async move || Json(project)))
        .fallback(web_asset)
        .layer(middleware::from_fn(move |request, next| {
            refuse_other_sites(own_host.clone(), request, next)
        }))
}

/// Refuses what another site's page sent: the browser of the owner reaches the daemon, so
/// any page they visit could otherwise stop the pipeline. A page whose own host name
/// resolves to this PC (DNS rebinding) could read everything too, so the name must be ours.
async fn refuse_other_sites(own_host: Option<Arc<str>>, request: Request, next: Next) -> Response {
    let host = request.headers().get(header::HOST);
    if host.is_some_and(|host| {
        !host
            .to_str()
            .is_ok_and(|h| known_host(h, own_host.as_deref()))
    }) {
        return (
            StatusCode::FORBIDDEN,
            "unknown host name: set `[notify] dashboard_url` to the address you open",
        )
            .into_response();
    }
    if request.method() == Method::POST && !same_site(request.headers()) {
        return (
            StatusCode::FORBIDDEN,
            "commands from another site are refused",
        )
            .into_response();
    }
    next.run(request).await
}

/// Whether a `Host` header names this daemon: an IP address, a name without a domain (such as
/// `localhost`), a Tailscale name, or the host of the configured dashboard URL. None of them
/// is a name a stranger can point at this PC.
fn known_host(host: &str, own_host: Option<&str>) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    };
    let name = name
        .trim_start_matches('[')
        .trim_end_matches([']', '.'])
        .to_ascii_lowercase();
    name.parse::<IpAddr>().is_ok()
        || !name.contains('.')
        || name.ends_with(".ts.net")
        || name.ends_with(".localhost")
        || own_host.is_some_and(|own| own.eq_ignore_ascii_case(&name))
}

/// Whether the request has no `Origin` (the CLI) or one that names the host it was sent to,
/// directly or through a proxy.
fn same_site(headers: &HeaderMap) -> bool {
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some((_, origin)) = origin.to_str().ok().and_then(|o| o.split_once("://")) else {
        return false;
    };
    [text("host"), text("x-forwarded-host")]
        .into_iter()
        .flatten()
        .any(|host| host.eq_ignore_ascii_case(origin))
}

#[derive(Deserialize)]
struct EntriesQuery {
    #[serde(default)]
    after: u64,
}

async fn transcript_entries(
    State(transcripts): State<PathBuf>,
    Path((issue, file)): Path<(u64, String)>,
    Query(query): Query<EntriesQuery>,
) -> Response {
    if !transcript_name(&file) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = transcripts.join(issue.to_string()).join(&file);
    match transcript::read_page(&path, query.after).await {
        Ok(page) => Json(page).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn milestones(State(driver): State<Handle>) -> Response {
    match driver.milestones().await {
        Ok(milestones) => Json(milestones).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
    }
}

async fn refresh(State(driver): State<Handle>) -> StatusCode {
    driver.refresh();
    StatusCode::NO_CONTENT
}

async fn hand_back(State(driver): State<Handle>, Path(issue): Path<u64>) -> Response {
    answer(driver.hand_back(issue).await)
}

async fn reply(
    State(driver): State<Handle>,
    Path(issue): Path<u64>,
    Json(request): Json<ReplyRequest>,
) -> Response {
    answer(driver.reply(issue, &request.text).await)
}

async fn talk(
    State(driver): State<Handle>,
    Path(issue): Path<u64>,
    Json(request): Json<ReplyRequest>,
) -> Response {
    answer(driver.talk(issue, &request.text).await)
}

async fn terminal(State(driver): State<Handle>, Path(issue): Path<u64>) -> Response {
    answer(driver.open_terminal(issue).await)
}

async fn dismiss(
    State(driver): State<Handle>,
    Path(issue): Path<u64>,
    Json(request): Json<DismissRequest>,
) -> Response {
    let command = Command::Dismiss {
        issue,
        kind: request.kind,
    };
    let dismissed = driver.send(command).await;
    if dismissed.is_ok() {
        // The next read lists the issue in its group again.
        driver.refresh();
    }
    answer(dismissed)
}

/// A transcript file, as `<transcripts>/<issue>/<file>`. Only names the runner writes
/// (`<step>-<attempt>.jsonl`, `setup.log`) are served, so no other file can be read.
async fn transcript(
    State(transcripts): State<PathBuf>,
    Path((issue, file)): Path<(u64, String)>,
) -> Response {
    if !transcript_name(&file) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::fs::read(transcripts.join(issue.to_string()).join(&file)).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

fn transcript_name(file: &str) -> bool {
    if file == "setup.log" {
        return true;
    }
    let Some((step, attempt)) = file
        .strip_suffix(".jsonl")
        .and_then(|stem| stem.rsplit_once('-'))
    else {
        return false;
    };
    matches!(step, "implement" | "review" | "ci")
        && !attempt.is_empty()
        && attempt.chars().all(|c| c.is_ascii_digit())
}

#[derive(Deserialize)]
struct StepsQuery {
    issue: Option<u64>,
    limit: Option<u32>,
}

async fn steps(
    State((driver, transcripts)): State<(Handle, PathBuf)>,
    Query(query): Query<StepsQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(DEFAULT_STEPS).clamp(1, MAX_STEPS);
    match driver.recent_steps(query.issue, limit).await {
        Ok(records) => {
            let entries: Vec<StepEntry> = records
                .into_iter()
                .map(|record| step_entry(record, &transcripts))
                .collect();
            Json(entries).into_response()
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")).into_response(),
    }
}

/// A step as the API lists it; `transcript` is set when its file exists. A step that ended
/// before its session has the output of the worktree's setup, when that ran.
fn step_entry(record: StepRecord, transcripts: &path::Path) -> StepEntry {
    let folder = transcripts.join(record.issue.to_string());
    let session = pipeline::transcript_url(record.issue, record.step, record.attempt);
    let file = session.rsplit('/').next().unwrap_or_default();
    let transcript = if folder.join(file).is_file() {
        Some(session)
    } else {
        setup_ran(&record, &folder.join("setup.log"))
            .then(|| format!("/api/transcripts/{}/setup.log", record.issue))
    };
    StepEntry {
        issue: record.issue,
        step: record.step,
        attempt: record.attempt,
        started_at: record.started_at,
        ended_at: record.ended_at,
        outcome: record.outcome.map(|outcome| match outcome {
            Outcome::Done => StepOutcome::Done,
            Outcome::Stopped => StepOutcome::Stopped,
            Outcome::Failed => StepOutcome::Failed,
            Outcome::Killed => StepOutcome::Killed,
        }),
        transcript,
    }
}

/// Whether the issue's setup log was written while step `record` ran. Each run writes it anew.
fn setup_ran(record: &StepRecord, log: &path::Path) -> bool {
    let written = std::fs::metadata(log)
        .and_then(|log| log.modified())
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok());
    written.is_some_and(|at| {
        at.as_secs() >= record.started_at
            && record.ended_at.is_none_or(|ended| at.as_secs() <= ended)
    })
}

async fn state(State(driver): State<Handle>) -> Json<DashboardState> {
    Json(driver.state())
}

async fn events(
    State(driver): State<Handle>,
) -> Sse<impl Stream<Item = Result<Event, axum::Error>>> {
    let states =
        WatchStream::new(driver.subscribe()).map(|state| Event::default().json_data(state));
    let pings = IntervalStream::new(interval_at(Instant::now() + PING, PING))
        // Browsers drop an event without data.
        .map(|_| Ok(Event::default().event("ping").data("1")));
    Sse::new(states.merge(pings))
}

async fn start(State(driver): State<Handle>, Json(request): Json<StartRequest>) -> Response {
    let milestone = match request.milestone {
        Some(wanted) => match spelled(&driver, wanted).await {
            Ok(title) => Some(title),
            Err(reason) => return (StatusCode::CONFLICT, reason).into_response(),
        },
        None => None,
    };
    answer(driver.send(Command::Start { milestone }).await)
}

async fn queue_add(State(driver): State<Handle>, Json(request): Json<QueueRequest>) -> Response {
    match spelled(&driver, request.milestone).await {
        Ok(milestone) => answer(driver.send(Command::Queue { milestone }).await),
        Err(reason) => (StatusCode::CONFLICT, reason).into_response(),
    }
}

async fn queue_remove(
    State(driver): State<Handle>,
    Json(QueueRequest { milestone }): Json<QueueRequest>,
) -> Response {
    let milestone = queued(&driver, milestone);
    answer(driver.send(Command::Unqueue { milestone }).await)
}

async fn queue_move(
    State(driver): State<Handle>,
    Json(MoveRequest { milestone, to }): Json<MoveRequest>,
) -> Response {
    let command = Command::Move {
        milestone: queued(&driver, milestone),
        to: to as usize,
    };
    answer(driver.send(command).await)
}

async fn parallel(
    State(driver): State<Handle>,
    Json(ParallelRequest { issues }): Json<ParallelRequest>,
) -> Response {
    answer(driver.send(Command::SetParallel { issues }).await)
}

/// The queued milestone `wanted` names, whatever its case; one that is not queued as given.
fn queued(driver: &Handle, wanted: String) -> String {
    let queue = driver.state().queue();
    let same = |title: &&String| title.to_lowercase() == wanted.trim().to_lowercase();
    match queue.iter().find(|title| **title == wanted) {
        Some(exact) => exact.clone(),
        None => queue.iter().find(same).cloned().unwrap_or(wanted),
    }
}

/// The milestone as GitHub spells it. One the repository does not have is refused with what
/// to tell the owner; when GitHub cannot be asked, the name is taken as given. A queued one
/// needs no asking: it may be closed by now.
async fn spelled(driver: &Handle, wanted: String) -> Result<String, String> {
    let wanted = queued(driver, wanted);
    if driver.state().milestone(&wanted).is_some() {
        return Ok(wanted);
    }
    match driver.milestones().await {
        Ok(open) => find_milestone(&open, &wanted),
        Err(error) => {
            tracing::warn!("cannot check the milestone: {error:#}");
            Ok(wanted)
        }
    }
}

/// The open milestone `wanted` names, whatever its case, or what to tell the owner.
fn find_milestone(open: &[MilestoneInfo], wanted: &str) -> Result<String, String> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return Err("milestone must not be empty".to_owned());
    }
    let exact = open.iter().find(|m| m.title == wanted);
    let found = exact.or_else(|| {
        open.iter()
            .find(|m| m.title.to_lowercase() == wanted.to_lowercase())
    });
    if let Some(found) = found {
        return Ok(found.title.clone());
    }
    if open.is_empty() {
        return Err("the repository has no open milestone".to_owned());
    }
    let titles: Vec<&str> = open.iter().map(|m| m.title.as_str()).collect();
    Err(format!(
        "there is no open milestone {wanted:?}; open: {}",
        titles.join(", ")
    ))
}

async fn pause(State(driver): State<Handle>) -> Response {
    answer(driver.send(Command::Pause).await)
}

async fn stop(State(driver): State<Handle>, request: Option<Json<StopRequest>>) -> Response {
    let issue = request.and_then(|Json(request)| request.issue);
    answer(driver.send(Command::Stop { issue }).await)
}

fn answer(result: Result<(), CommandError>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(CommandError::Rejected(reason)) => (StatusCode::CONFLICT, reason).into_response(),
        Err(error @ CommandError::Storage(_)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response()
        }
        Err(error @ CommandError::Github(_)) => {
            (StatusCode::BAD_GATEWAY, error.to_string()).into_response()
        }
        Err(error @ CommandError::DriverGone) => {
            (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response()
        }
    }
}

/// Serves the dashboard's files; unknown paths get `index.html` so the page handles them.
async fn web_asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let wanted = if path.is_empty() { "index.html" } else { path };
    match WebAssets::get(wanted).or_else(|| WebAssets::get("index.html")) {
        Some(file) => {
            let mime = file.metadata.mimetype().to_owned();
            ([(header::CONTENT_TYPE, mime)], file.data).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            "The dashboard is not built yet: run `npm run build` in web/.",
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::fake::FakeGithub;
    use crate::model::RunState;
    use crate::pipeline;
    use crate::runner::fake::FakeRunner;
    use crate::store::Store;
    use crate::worktree::fake::FakeWorkspace;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    fn app_with(transcripts: PathBuf) -> Router {
        app_with_store(transcripts, Store::open_in_memory().unwrap())
    }

    fn app_with_store(transcripts: PathBuf, store: Store) -> Router {
        let config = pipeline::DriverConfig {
            owner: "owner".to_owned(),
            interval: std::time::Duration::from_secs(60),
            step_timeout: std::time::Duration::from_secs(60),
            plugin_dir: PathBuf::from("plugin"),
            data_dir: PathBuf::from("data"),
            no_checks_grace: std::time::Duration::from_secs(60),
            no_auto_merge_labels: Vec::new(),
            merge_method: crate::github::MergeMethod::Merge,
            implement: crate::config::DEFAULT_IMPLEMENT.to_owned(),
            max_waiting_prs: 3,
        };
        router(
            pipeline::spawn(
                DashboardState::default(),
                store,
                std::sync::Arc::new(FakeGithub::with("M1", Vec::new())),
                std::sync::Arc::new(FakeRunner::default()),
                std::sync::Arc::new(FakeWorkspace::default()),
                config,
            ),
            transcripts,
            "o/r",
            Some("https://hours.example.com/"),
        )
    }

    fn app() -> Router {
        app_with(PathBuf::from("does-not-exist"))
    }

    async fn get_text(app: Router, path: &str) -> (StatusCode, String) {
        let response = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// A browser drops an event whose data is empty, and then takes the connection for dead.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_event_stream_sends_pings_with_data() {
        let response = app_with(PathBuf::new())
            .oneshot(Request::get("/api/events").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let mut stream = response.into_body().into_data_stream();
        let mut text = String::new();
        while !text.contains("event: ping") {
            let bytes = StreamExt::next(&mut stream).await.unwrap().unwrap();
            text.push_str(std::str::from_utf8(&bytes).unwrap());
        }
        assert!(text.ends_with("event: ping\ndata: 1\n\n"), "{text}");
    }

    #[tokio::test]
    async fn a_transcript_is_served_as_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("7")).unwrap();
        std::fs::write(
            dir.path().join("7").join("implement-1.jsonl"),
            "{\"type\":\"x\"}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("7").join("secret.txt"), "no").unwrap();
        let app = app_with(dir.path().to_owned());

        let (status, body) = get_text(app.clone(), "/api/transcripts/7/implement-1.jsonl").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "{\"type\":\"x\"}\n");
        for path in [
            "/api/transcripts/7/secret.txt",
            "/api/transcripts/7/review-1.jsonl",
            "/api/transcripts/7/..%2Fimplement-1.jsonl",
            "/api/transcripts/x/implement-1.jsonl",
        ] {
            let status = get_text(app.clone(), path).await.0;
            assert!(status.is_client_error(), "{path}: {status}");
        }
    }

    #[tokio::test]
    async fn steps_list_newest_first_with_their_transcripts() {
        use crate::model::Step;
        use crate::store::NewStep;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("7")).unwrap();
        std::fs::write(dir.path().join("7").join("implement-1.jsonl"), "").unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let new = |issue, step| NewStep {
            issue,
            step,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: None,
            started_at: 1_000,
        };
        let implement = store.start_step(&new(7, Step::Implement)).unwrap();
        store.end_step(implement, 1_500, Outcome::Done).unwrap();
        store.start_step(&new(7, Step::Ci)).unwrap();
        store.start_step(&new(8, Step::Implement)).unwrap();
        let app = app_with_store(dir.path().to_owned(), store);

        let (status, body) = get_text(app.clone(), "/api/steps").await;
        assert_eq!(status, StatusCode::OK);
        let all: Vec<StepEntry> = serde_json::from_str(&body).unwrap();
        let listed: Vec<(u64, Step)> = all.iter().map(|e| (e.issue, e.step)).collect();
        assert_eq!(
            listed,
            [(8, Step::Implement), (7, Step::Ci), (7, Step::Implement)]
        );

        let body = get_text(app.clone(), "/api/steps?issue=7&limit=5").await.1;
        let seven: Vec<StepEntry> = serde_json::from_str(&body).unwrap();
        assert_eq!(seven.len(), 2);
        assert_eq!(seven[0].transcript, None, "no file, no link");
        assert_eq!(
            seven[1].transcript.as_deref(),
            Some("/api/transcripts/7/implement-1.jsonl")
        );
        assert_eq!(seven[1].outcome, Some(StepOutcome::Done));

        let body = get_text(app, "/api/steps?limit=1").await.1;
        assert_eq!(
            serde_json::from_str::<Vec<StepEntry>>(&body).unwrap().len(),
            1
        );
    }

    #[test]
    fn only_runner_file_names_are_transcripts() {
        for good in [
            "implement-1.jsonl",
            "review-2.jsonl",
            "ci-10.jsonl",
            "setup.log",
        ] {
            assert!(transcript_name(good), "{good}");
        }
        for bad in [
            "implement-.jsonl",
            "x-1.jsonl",
            "ci-1.json",
            "../ci-1.jsonl",
            "ci-1a.jsonl",
        ] {
            assert!(!transcript_name(bad), "{bad}");
        }
    }

    async fn get_state(app: Router) -> DashboardState {
        let response = app
            .oneshot(Request::get("/api/state").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn start_then_state_shows_running() {
        let app = app();
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/start")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"milestone":"M1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let state = get_state(app).await;
        assert_eq!(state.run_state, RunState::Running);
        assert_eq!(state.queue(), ["M1"]);
    }

    #[tokio::test]
    async fn a_rejected_command_answers_conflict() {
        let response = app()
            .oneshot(Request::post("/api/pause").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    async fn post_with(app: Router, path: &str, headers: &[(&str, &str)], body: &str) -> Response {
        let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        app.oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn start_takes_the_milestone_as_github_spells_it() {
        let app = app();
        let missing = post_with(app.clone(), "/api/start", &[], r#"{"milestone":"M9"}"#).await;
        assert_eq!(missing.status(), StatusCode::CONFLICT);
        let body = to_bytes(missing.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body),
            "there is no open milestone \"M9\"; open: M1"
        );

        let found = post_with(app.clone(), "/api/start", &[], r#"{"milestone":" m1 "}"#).await;
        assert_eq!(found.status(), StatusCode::NO_CONTENT);
        assert_eq!(get_state(app).await.queue(), ["M1"]);
    }

    #[tokio::test]
    async fn the_queue_and_the_issues_at_once_change_over_the_api() {
        let app = app();
        let post = |path: &'static str, body: &'static str| {
            let app = app.clone();
            async move { post_with(app, path, &[], body).await.status() }
        };
        let ok = StatusCode::NO_CONTENT;
        let no = StatusCode::CONFLICT;
        assert_eq!(post("/api/queue/add", r#"{"milestone":"m1"}"#).await, ok);
        assert_eq!(post("/api/queue/add", r#"{"milestone":"M1"}"#).await, no);
        assert_eq!(post("/api/queue/add", r#"{"milestone":"M9"}"#).await, no);
        assert_eq!(
            post("/api/queue/move", r#"{"milestone":"M1","to":3}"#).await,
            ok
        );
        assert_eq!(post("/api/parallel", r#"{"issues":2}"#).await, ok);
        assert_eq!(post("/api/parallel", r#"{"issues":99}"#).await, no);
        assert_eq!(post("/api/issues/7/reply", r#"{"text":" "}"#).await, no);
        let state = get_state(app.clone()).await;
        assert_eq!((state.queue(), state.parallel), (vec!["M1".to_owned()], 2));
        assert_eq!(state.run_state, RunState::Idle, "nothing started yet");

        assert_eq!(post("/api/start", r#"{"milestone":null}"#).await, ok);
        assert_eq!(get_state(app.clone()).await.run_state, RunState::Running);
        assert_eq!(post("/api/queue/remove", r#"{"milestone":"m1"}"#).await, ok);
        assert_eq!(get_state(app.clone()).await.run_state, RunState::Idle);
    }

    #[tokio::test]
    async fn a_command_from_another_site_is_refused() {
        for (headers, status) in [
            (vec![], StatusCode::NO_CONTENT),
            (
                vec![("host", "pc.ts.net"), ("origin", "https://pc.ts.net")],
                StatusCode::NO_CONTENT,
            ),
            (
                vec![
                    ("host", "127.0.0.1:7400"),
                    ("x-forwarded-host", "pc.ts.net"),
                    ("origin", "https://pc.ts.net"),
                ],
                StatusCode::NO_CONTENT,
            ),
            (
                vec![
                    ("host", "127.0.0.1:7400"),
                    ("origin", "https://evil.example"),
                ],
                StatusCode::FORBIDDEN,
            ),
            (
                vec![("host", "127.0.0.1:7400"), ("origin", "null")],
                StatusCode::FORBIDDEN,
            ),
        ] {
            let response = post_with(app(), "/api/refresh", &headers, "").await;
            assert_eq!(response.status(), status, "{headers:?}");
        }
    }

    #[tokio::test]
    async fn an_unknown_host_name_is_refused() {
        for (host, status) in [
            ("127.0.0.1:7400", StatusCode::OK),
            ("[::1]:7400", StatusCode::OK),
            ("localhost:7400", StatusCode::OK),
            ("pc", StatusCode::OK),
            ("pc.tail1234.ts.net", StatusCode::OK),
            ("hours.example.com", StatusCode::OK),
            ("evil.example:7400", StatusCode::FORBIDDEN),
            ("ts.net.evil.example", StatusCode::FORBIDDEN),
            ("127.0.0.1.evil.example:7400", StatusCode::FORBIDDEN),
        ] {
            let request = Request::get("/api/state").header("host", host);
            let response = app()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{host}");
        }
    }

    #[tokio::test]
    async fn a_stop_names_the_issue_it_is_for() {
        let app = app();
        post_with(app.clone(), "/api/start", &[], r#"{"milestone":"M1"}"#).await;
        let stale = post_with(app.clone(), "/api/stop", &[], r#"{"issue":7}"#).await;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        // The CLI sends no body.
        let stop = Request::post("/api/stop").body(Body::empty()).unwrap();
        let response = app.oneshot(stop).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[test]
    fn a_step_that_ended_in_the_setup_shows_its_log() {
        use crate::model::Step;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("7")).unwrap();
        std::fs::write(dir.path().join("7").join("setup.log"), "npm ERR!").unwrap();
        let now = crate::client::now_unix();
        let record = |started_at, ended_at| StepRecord {
            id: 1,
            issue: 7,
            step: Step::Implement,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: None,
            started_at,
            ended_at,
            outcome: Some(Outcome::Failed),
            talked_to: None,
        };
        let shown = |record| step_entry(record, dir.path()).transcript;
        assert_eq!(
            shown(record(now - 5, Some(now + 5))).as_deref(),
            Some("/api/transcripts/7/setup.log")
        );
        // The log is of a later run.
        assert_eq!(shown(record(now - 60, Some(now - 30))), None);
        // This step ran no setup.
        assert_eq!(shown(record(now + 30, None)), None);
    }

    #[tokio::test]
    async fn milestones_and_the_project_are_listed() {
        let (status, body) = get_text(app(), "/api/milestones").await;
        assert_eq!(status, StatusCode::OK);
        let open: Vec<MilestoneInfo> = serde_json::from_str(&body).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].title, "M1");

        let body = get_text(app(), "/api/project").await.1;
        let project: ProjectInfo = serde_json::from_str(&body).unwrap();
        assert_eq!(project.repo, "o/r");
        assert_eq!(project.version, env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn dismissing_what_is_not_there_is_a_conflict() {
        let response = post_with(app(), "/api/issues/7/dismiss", &[], r#"{"kind":"failed"}"#).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn transcript_entries_come_in_parts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("7")).unwrap();
        let file = dir.path().join("7").join("setup.log");
        std::fs::write(&file, "one\n").unwrap();
        let app = app_with(dir.path().to_owned());
        let page = |body: String| {
            let page: crate::model::TranscriptPage = serde_json::from_str(&body).unwrap();
            let texts: Vec<String> = page.entries.into_iter().map(|e| e.text).collect();
            (texts, page.next)
        };
        let path = "/api/transcripts/7/setup.log/entries";
        let (texts, next) = page(get_text(app.clone(), path).await.1);
        assert_eq!(texts, ["one"]);
        std::fs::write(&file, "one\ntwo\n").unwrap();
        let (texts, _) = page(
            get_text(app.clone(), &format!("{path}?after={next}"))
                .await
                .1,
        );
        assert_eq!(texts, ["two"]);
        let status = get_text(app, "/api/transcripts/7/review-1.jsonl/entries")
            .await
            .0;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_unknown_api_path_is_not_found() {
        let response = app()
            .oneshot(Request::get("/api/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
