use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use spool::config::Config;
use spool::http::{AppState, router};
use spool::store::Store;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "spool",
    version,
    about = "Content-addressed document store server"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start the HTTP server.
    Serve {
        /// Path to the YAML configuration file.
        #[arg(long)]
        config: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Serve { config } => match run_serve(config).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                tracing::error!(error = %err, "spool server failed");
                ExitCode::FAILURE
            }
        },
    }
}

async fn run_serve(config_path: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let config = Arc::new(Config::load(&config_path)?);
    let store = Store::open(&config.data_dir)?;
    let bind = config.bind.clone();

    let app = router(AppState {
        store,
        config: config.clone(),
    });

    let listener = TcpListener::bind(&bind).await?;
    let local_addr = listener.local_addr()?;
    tracing::info!(addr = %local_addr, data_dir = %config.data_dir.display(), "spool listening");

    // Graceful shutdown waits for in-flight requests, but event long-polls and
    // SSE streams (the web UI's live tape, `watch()` clients, MCP streams) can
    // stay open for a long time or forever. So after the first signal, wait at
    // most SHUTDOWN_GRACE for them, and exit at once on a second signal.
    let stopping = Arc::new(tokio::sync::Notify::new());
    let signalled = stopping.clone();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        shutdown_signal().await;
        tracing::info!(
            grace_secs = SHUTDOWN_GRACE.as_secs(),
            "shutting down; waiting for open requests (press Ctrl+C again to exit now)"
        );
        signalled.notify_one();
    });
    let deadline = async {
        stopping.notified().await;
        tokio::select! {
            () = tokio::time::sleep(SHUTDOWN_GRACE) => {
                tracing::warn!("open requests did not finish in time; exiting");
            }
            () = shutdown_signal() => {
                tracing::warn!("second signal; exiting without waiting");
            }
        }
    };

    tokio::select! {
        res = server => {
            res?;
            tracing::info!("spool server shut down cleanly");
        }
        () = deadline => {}
    }
    Ok(())
}

/// How long shutdown waits for open requests (long-polls, streams) to finish.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
