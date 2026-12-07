use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use afterhours::client::{self, Client};
use afterhours::config::{self, Config};
use afterhours::github::{self, GraphqlGithub};
use afterhours::runner::ClaudeRunner;
use afterhours::store::{self, Store};
use afterhours::worktree::GitWorkspace;
use afterhours::{api, init, notify, pipeline, plugin, setup};
use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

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
    /// Launch the pipeline on a milestone.
    Start { milestone: String },
    /// Let the current issue finish, then wait.
    Pause,
    /// Kill the running session now; its issue goes to "needs you".
    Stop,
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let config_path = match cli.config {
        Some(path) => path,
        None => config::default_path()?,
    };
    if let Cmd::Init { path, force } = &cli.command {
        return init::run(path, &config_path, *force).await;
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
        Cmd::Start { milestone } => client.start(&milestone).await,
        Cmd::Pause => client.pause().await,
        Cmd::Stop => client.stop().await,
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
            print!("{}", client::render_transcript(&text));
            Ok(())
        }
    }
}

async fn serve(config: Config) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    if config.project.repo.trim().is_empty() {
        bail!("no project set up: run `afterhours init` in the project's checkout");
    }
    let Some(checkout) = config.project.path.clone() else {
        bail!("set `[project] path` to the project's checkout (see config.example.toml)");
    };
    let owner = match config.project.owner.clone() {
        Some(owner) => owner,
        None => github::gh_login()
            .await
            .context("cannot find the owner; set `[project] owner` or sign in with `gh`")?,
    };
    let data_dir = config.data_dir()?;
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

    let addr = SocketAddr::from(([127, 0, 0, 1], config.server.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;
    tracing::info!(repo = %config.project.repo, %owner, "dashboard at http://{addr}");

    axum::serve(listener, api::router(driver, transcripts))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
