//! The daemon's HTTP API, its live event stream and the embedded dashboard files.
//!
//! The CLI and the dashboard use the same routes:
//!
//! | Route              | Does                                                    |
//! |--------------------|---------------------------------------------------------|
//! | `GET /api/state`   | The current [`DashboardState`] as JSON                  |
//! | `GET /api/events`  | Server-Sent Events: the full state on every change      |
//! | `POST /api/start`  | Launches on a milestone ([`StartRequest`] body)         |
//! | `POST /api/pause`  | Lets the current issue finish, then waits               |
//! | `POST /api/stop`   | Kills the running session now                           |
//! | `GET /api/steps`   | The newest steps from the run log ([`StepEntry`]), newest first; `?issue=7` for one issue, `?limit=20` (at most 200) |
//! | `GET /api/transcripts/{issue}/{file}` | A session transcript (`implement-1.jsonl`) as text |
//!
//! Commands answer 204 when applied, 409 with the reason when rejected, 500 when the run
//! log cannot record them.

use std::path::PathBuf;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, Uri, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use rust_embed::RustEmbed;
use serde::Deserialize;
use tokio_stream::{Stream, StreamExt, wrappers::WatchStream};

use crate::model::{DashboardState, StartRequest, StepEntry, StepOutcome};
use crate::pipeline::{self, Command, CommandError, Handle};
use crate::store::{Outcome, StepRecord};

/// How many steps `GET /api/steps` lists without `limit`, and at most.
pub const DEFAULT_STEPS: u32 = 20;
const MAX_STEPS: u32 = 200;

/// The built dashboard (`npm run build` in `web/`). In debug builds rust-embed reads the
/// folder from disk; release builds embed it in the executable.
#[derive(RustEmbed)]
#[folder = "web/dist/"]
#[allow_missing = true]
struct WebAssets;

/// All routes, bound to the driver; transcripts are read from `transcripts`.
pub fn router(driver: Handle, transcripts: PathBuf) -> Router {
    Router::new()
        .route("/api/state", get(state))
        .route("/api/events", get(events))
        .route("/api/start", post(start))
        .route("/api/pause", post(pause))
        .route("/api/stop", post(stop))
        .with_state(driver.clone())
        .route(
            "/api/steps",
            get(steps).with_state((driver, transcripts.clone())),
        )
        .route(
            "/api/transcripts/{issue}/{file}",
            get(transcript).with_state(transcripts),
        )
        .fallback(web_asset)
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

/// A step as the API lists it; `transcript` is set when its file exists.
fn step_entry(record: StepRecord, transcripts: &std::path::Path) -> StepEntry {
    let url = pipeline::transcript_url(record.issue, record.step, record.attempt);
    let file = url.rsplit('/').next().unwrap_or_default();
    let exists = transcripts
        .join(record.issue.to_string())
        .join(file)
        .is_file();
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
        transcript: exists.then_some(url),
    }
}

async fn state(State(driver): State<Handle>) -> Json<DashboardState> {
    Json(driver.state())
}

async fn events(
    State(driver): State<Handle>,
) -> Sse<impl Stream<Item = Result<Event, axum::Error>>> {
    let stream =
        WatchStream::new(driver.subscribe()).map(|state| Event::default().json_data(state));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn start(State(driver): State<Handle>, Json(request): Json<StartRequest>) -> Response {
    command(
        &driver,
        Command::Start {
            milestone: request.milestone,
        },
    )
    .await
}

async fn pause(State(driver): State<Handle>) -> Response {
    command(&driver, Command::Pause).await
}

async fn stop(State(driver): State<Handle>) -> Response {
    command(&driver, Command::Stop).await
}

async fn command(driver: &Handle, command: Command) -> Response {
    match driver.send(command).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(CommandError::Rejected(reason)) => (StatusCode::CONFLICT, reason).into_response(),
        Err(error @ CommandError::Storage(_)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response()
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
        };
        router(
            pipeline::spawn(
                DashboardState::default(),
                store,
                std::sync::Arc::new(FakeGithub::default()),
                std::sync::Arc::new(FakeRunner::default()),
                std::sync::Arc::new(FakeWorkspace::default()),
                config,
            ),
            transcripts,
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
        assert_eq!(state.milestone.as_deref(), Some("M1"));
    }

    #[tokio::test]
    async fn a_rejected_command_answers_conflict() {
        let response = app()
            .oneshot(Request::post("/api/pause").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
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
