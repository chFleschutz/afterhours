use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afterhours::client::{self, Client};
use afterhours::config::{self, Config};
use afterhours::github::{self, GraphqlGithub};
use afterhours::runner::ClaudeRunner;
use afterhours::store::{self, Store};
use afterhours::worktree::GitWorkspace;
use afterhours::{api, awake, init, notify, pipeline, plugin, setup, transcript};
use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

/// Runs the agent pipeline and serves its dashboard.
#[derive(Parser)]
#[command(name = "afterhours", version)]
struct Cli {
    /// Path to the config file. Default: %LOCALAPPDATA%\afterhours\config.toml.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Point afterhours at the project checked out here: write the config, create the
    /// labels and check what sessions need.
    Init {
        /// A folder inside the project's checkout.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Replace an existing config file, which points at another project.
        #[arg(long)]
        force: bool,
    },
    /// Run the daemon: the driver loop plus the API and dashboard on 127.0.0.1.
    Serve,
    /// Show the dashboard groups in the terminal.
    Status,
    /// Run the pipeline on its queue; a milestone named here joins the queue first.
    Start { milestone: Option<String> },
    /// Let the running issues finish, then wait.
    Pause,
    /// Kill the running sessions now; their issues go to "needs you". With an issue, only its
    /// session ends and the others go on.
    Stop { issue: Option<u64> },
    /// Show or change the queue of milestones.
    Queue {
        #[command(subcommand)]
        change: Option<QueueCmd>,
    },
    /// Set how many issues run at once.
    Parallel { issues: u32 },
    /// Answer or instruct an issue's session: the text goes to the session and on GitHub, and
    /// the issue goes on.
    Reply { issue: u64, text: String },
    /// Give a stopped, failed or answered issue back to the driver: unassign it and remove
    /// `needs-design`. It goes on where it was.
    HandBack { issue: u64 },
    /// Without an issue, the recent steps; with one, its latest transcript as text.
    Logs { issue: Option<u64> },
    /// Register a hidden Task Scheduler task that runs `serve` with this config at logon.
    Install,
    /// Remove the logon task.
    Uninstall,
    /// Create the labels the pipeline reads (needs-design, idea, auto-merge) in the
    /// configured repository when missing.
    Labels,
}

#[derive(Subcommand)]
enum QueueCmd {
    /// Put a milestone at the end of the queue.
    Add { milestone: String },
    /// Take a milestone off the queue; an issue of it that runs finishes.
    Remove { milestone: String },
    /// Put a queued milestone first.
    First { milestone: String },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let named = cli.config.is_some();
    let config_path = match cli.config {
        Some(path) => path,
        None => config::default_path()?,
    };
    if let Cmd::Init { path, force } = &cli.command {
        return init::run(path, &config_path, *force).await;
    }
    // Without a file the defaults do, but not when the owner named one.
    if named && !config_path.exists() {
        bail!("there is no config file at {}", config_path.display());
    }
    let config = Config::load(&config_path)?;
    let client = Client::new(config.api_base());
    match cli.command {
        Cmd::Init { .. } => unreachable!("handled before the config is loaded"),
        Cmd::Serve => serve(config).await,
        Cmd::Status => {
            let state = client.state().await?;
            print!("{}", client::render_status(&state, client::now_unix()));
            Ok(())
        }
        Cmd::Start { milestone } => {
            client.start(milestone).await?;
            answer(&client).await
        }
        Cmd::Pause => {
            client.pause().await?;
            answer(&client).await
        }
        Cmd::Stop { issue } => {
            client.stop(issue).await?;
            answer(&client).await
        }
        Cmd::Queue { change } => {
            match change {
                Some(QueueCmd::Add { milestone }) => client.queue_add(milestone).await?,
                Some(QueueCmd::Remove { milestone }) => client.queue_remove(milestone).await?,
                Some(QueueCmd::First { milestone }) => client.queue_first(milestone).await?,
                None => {}
            }
            answer(&client).await
        }
        Cmd::Parallel { issues } => {
            client.parallel(issues).await?;
            println!("Issues at once: {issues}");
            Ok(())
        }
        Cmd::Reply { issue, text } => {
            client.reply(issue, text).await?;
            println!("#{issue}'s session gets your message.");
            answer(&client).await
        }
        Cmd::HandBack { issue } => {
            client.hand_back(issue).await?;
            println!("#{issue} is back with afterhours.");
            answer(&client).await
        }
        Cmd::Install => {
            let spec = setup::this_task(&config_path)?;
            setup::register_task(setup::TASK_NAME, &setup::task_xml(&spec))?;
            println!(
                "Registered the Task Scheduler task {:?}: at {}'s logon it runs",
                setup::TASK_NAME,
                spec.user
            );
            println!(
                "  \"{}\" serve --config \"{}\"",
                spec.exe.display(),
                spec.config.display()
            );
            println!("To start it now: schtasks /Run /TN {}", setup::TASK_NAME);
            if setup::is_build_output(&spec.exe) {
                println!(
                    "Warning: this executable is cargo build output, which the next build \
                     replaces and `cargo clean` deletes. Install from a copy that stays put."
                );
            }
            Ok(())
        }
        Cmd::Uninstall => {
            setup::delete_task(setup::TASK_NAME)?;
            println!(
                "Removed the Task Scheduler task {:?}. A daemon running now keeps running.",
                setup::TASK_NAME
            );
            Ok(())
        }
        Cmd::Labels => {
            if config.project.repo.trim().is_empty() {
                bail!("no project set up: run `afterhours init` in the project's checkout");
            }
            let github = GraphqlGithub::connect(&config.project.repo).await?;
            let created = setup::create_labels(&github).await?;
            if created.is_empty() {
                println!("{} has every label already.", config.project.repo);
            } else {
                println!("Created in {}: {}", config.project.repo, created.join(", "));
            }
            Ok(())
        }
        Cmd::Logs { issue: None } => {
            let steps = client.steps(None, api::DEFAULT_STEPS).await?;
            print!("{}", client::render_steps(&steps, client::now_unix()));
            Ok(())
        }
        Cmd::Logs { issue: Some(issue) } => {
            let steps = client.steps(Some(issue), 200).await?;
            let Some(path) = steps.iter().find_map(|step| step.transcript.as_deref()) else {
                bail!("issue #{issue} has no session transcript yet");
            };
            let text = client.text(path).await?;
            println!("{path}\n");
            if path.ends_with(".log") {
                println!("{}", text.trim_end());
            } else {
                print!("{}", transcript::render(&transcript::entries(&text)));
            }
            Ok(())
        }
    }
}

/// Says what the daemon does now, after a command.
async fn answer(client: &Client) -> anyhow::Result<()> {
    print!("{}", client::render_answer(&client.state().await?));
    Ok(())
}

/// The daemon's log file in the data directory; the logon task has no console to read.
const LOG_FILE: &str = "afterhours.log";
/// A log past this size starts a new file; one older file is kept.
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Logs to the console and to [`LOG_FILE`]. Only the daemon that has the port may `rotate`
/// the file: another one may be writing to it.
fn start_logging(data_dir: &Path, rotate: bool) -> anyhow::Result<()> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create {}", data_dir.display()))?;
    let path = data_dir.join(LOG_FILE);
    if rotate && std::fs::metadata(&path).is_ok_and(|log| log.len() > MAX_LOG_BYTES) {
        // Best effort: with the old file in use, the log just goes on in it.
        let _ = std::fs::rename(&path, data_dir.join(format!("{LOG_FILE}.1")));
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(fmt::layer())
        .with(fmt::layer().with_ansi(false).with_writer(Mutex::new(file)))
        .init();
    Ok(())
}

/// How often, and how far apart, the daemon asks `gh` for the owner: right after a logon the
/// network may not be up yet.
const OWNER_TRIES: u32 = 20;
const OWNER_WAIT: Duration = Duration::from_secs(15);

async fn find_owner() -> anyhow::Result<String> {
    let mut tries = 1;
    loop {
        match github::gh_login().await {
            Ok(owner) => return Ok(owner),
            Err(error) if tries < OWNER_TRIES => {
                tracing::warn!("cannot ask gh who the owner is, trying again: {error:#}");
                tries += 1;
                tokio::time::sleep(OWNER_WAIT).await;
            }
            Err(error) => {
                return Err(error)
                    .context("cannot find the owner; set `[project] owner` or sign in with `gh`");
            }
        }
    }
}

async fn serve(config: Config) -> anyhow::Result<()> {
    let data_dir = config.data_dir()?;
    // Before anything else: a second daemon must not touch the first one's log or run log.
    let addr = SocketAddr::from(([127, 0, 0, 1], config.server.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {addr}; does afterhours run already?"));
    start_logging(&data_dir, listener.is_ok())?;
    let served = match listener {
        Ok(listener) => run_daemon(config, data_dir, listener).await,
        Err(error) => Err(error),
    };
    if let Err(error) = &served {
        tracing::error!("the daemon ended: {error:#}");
    }
    served
}

async fn run_daemon(
    config: Config,
    data_dir: PathBuf,
    listener: tokio::net::TcpListener,
) -> anyhow::Result<()> {
    let addr = listener.local_addr()?;
    if config.project.repo.trim().is_empty() {
        bail!("no project set up: run `afterhours init` in the project's checkout");
    }
    let Some(checkout) = config.project.path.clone() else {
        bail!("set `[project] path` to the project's checkout (see config.example.toml)");
    };
    let owner = match config.project.owner.clone() {
        Some(owner) => owner,
        None => find_owner().await?,
    };
    let store = {
        let data_dir = data_dir.clone();
        tokio::task::spawn_blocking(move || Store::open_data_dir(&data_dir)).await??
    };
    tracing::info!("run log in {}", data_dir.display());
    let plugin_dir = plugin::install(&data_dir)?;
    tracing::info!("skills in {}", plugin_dir.display());
    let github = GraphqlGithub::connect(&config.project.repo).await?;
    let runner = ClaudeRunner::new(config.project.claude.as_deref())?;
    let transcripts = data_dir.join(store::TRANSCRIPTS_DIR);
    let workspace = GitWorkspace {
        checkout,
        setup: config.project.setup.clone(),
        git_bash: config.project.git_bash(),
        timeout: config.project.step_timeout(),
        logs: transcripts.clone(),
        changing: Arc::default(),
    };
    let driver_config = pipeline::DriverConfig {
        owner: owner.clone(),
        interval: Duration::from_secs(config.project.poll_seconds.max(10)),
        step_timeout: config.project.step_timeout(),
        plugin_dir,
        data_dir: data_dir.clone(),
        no_checks_grace: Duration::from_secs(10 * 60),
        no_auto_merge_labels: config.project.no_auto_merge_labels.clone(),
        merge_method: config.project.merge_method,
        implement: config.project.implement.clone(),
        max_waiting_prs: config.project.max_waiting_prs,
    };
    let driver = pipeline::start(
        store,
        Arc::new(github),
        Arc::new(runner),
        Arc::new(workspace),
        driver_config,
    )
    .await?;
    if let Some(ntfy_url) = &config.notify.ntfy_url {
        let ntfy = notify::Ntfy::new(ntfy_url)?;
        notify::spawn(
            driver.subscribe(),
            Arc::new(ntfy),
            config.notify.dashboard_url.clone(),
        );
        tracing::info!("phone pushes on");
    }

    awake::spawn(driver.subscribe());
    tracing::info!(repo = %config.project.repo, %owner, "dashboard at http://{addr}");

    let app = api::router(
        driver,
        transcripts,
        &config.project.repo,
        config.notify.dashboard_url.as_deref(),
    );
    tokio::select! {
        served = async { axum::serve(listener, app).await } => served?,
        // An open dashboard holds its event stream for good, so nothing waits for it. A
        // running session ends with the daemon and is resumed at the next start.
        _ = tokio::signal::ctrl_c() => tracing::info!("stopped by Ctrl+C"),
    }
    Ok(())
}
