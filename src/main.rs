use std::net::SocketAddr;
use std::path::PathBuf;

use afterhours::client::{self, Client};
use afterhours::config::Config;
use afterhours::store::Store;
use afterhours::{api, pipeline};
use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

/// Runs the agent pipeline and serves its dashboard.
#[derive(Parser)]
#[command(name = "afterhours", version)]
struct Cli {
    /// Path to the config file.
    #[arg(long, global = true, default_value = "config.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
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
    /// Follow a session's output (not implemented yet).
    Logs { issue: Option<u64> },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    let client = Client::new(config.api_base());
    match cli.command {
        Cmd::Serve => serve(config).await,
        Cmd::Status => {
            let state = client.state().await?;
            print!("{}", client::render_status(&state, client::now_unix()));
            Ok(())
        }
        Cmd::Start { milestone } => client.start(&milestone).await,
        Cmd::Pause => client.pause().await,
        Cmd::Stop => client.stop().await,
        Cmd::Logs { issue } => {
            let which = issue.map_or_else(
                || "the running session".to_owned(),
                |n| format!("issue #{n}"),
            );
            bail!("`afterhours logs` is not implemented yet (asked for {which})")
        }
    }
}

async fn serve(config: Config) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let data_dir = config.data_dir()?;
    let store = {
        let data_dir = data_dir.clone();
        tokio::task::spawn_blocking(move || Store::open_data_dir(&data_dir)).await??
    };
    tracing::info!("run log in {}", data_dir.display());
    let driver = pipeline::start(store).await?;
    let addr = SocketAddr::from(([127, 0, 0, 1], config.server.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;
    tracing::info!(repo = %config.project.repo, "dashboard at http://{addr}");

    axum::serve(listener, api::router(driver))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
