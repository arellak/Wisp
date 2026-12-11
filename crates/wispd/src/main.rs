mod daemon;

use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use tokio::sync::Notify;
use tracing::{info, warn};
use wisp_core::{
    Config, Paths,
    logging::{self, LevelFilter, LogApp, LogOptions},
};
use wisp_ipc::{Client, Endpoint, EventBus, Instance, Listener, PeerInfo, Server};

use crate::daemon::Daemon;

#[derive(Parser)]
#[command(version, about = "Wisp host daemon")]
struct Args {
    /// Ask an already running wispd to show its window
    #[arg(long)]
    show: bool,
    /// Serve the control endpoint under this name instead of the per-user default
    #[arg(long, env = "WISP_IPC_ENDPOINT", hide = true)]
    endpoint: Option<String>,
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let paths = Paths::from_env()?;
    paths
        .ensure()
        .with_context(|| format!("cannot create {}", paths.data_dir.display()))?;
    let _log = logging::init(LogOptions {
        app: LogApp::Daemon,
        dir: Some(paths.logs_dir()),
        stderr: true,
        default_level: LevelFilter::INFO,
    })?;
    let endpoint = match &args.endpoint {
        Some(name) => Endpoint::named(name)?,
        None => Endpoint::for_current_user()?,
    };
    match wisp_ipc::acquire(&endpoint, PeerInfo::new("wispd")).await? {
        Instance::Primary(listener) => serve(listener, &paths).await,
        Instance::Secondary(client) => {
            hand_over(&client, args.show).await;
            Ok(())
        }
    }
}

async fn hand_over(client: &Client, show: bool) {
    info!(
        version = %client.server().server.version,
        "wispd is already running",
    );
    if show && let Err(e) = client.show_gui().await {
        warn!(error = %e, "the running wispd could not show its window");
    }
}

async fn serve(listener: Listener, paths: &Paths) -> anyhow::Result<()> {
    let config_path = paths.config_file();
    let loaded = Config::load(&config_path)?;
    for key in &loaded.unknown_keys {
        warn!(key, "ignoring unknown config key");
    }
    let shutdown = Arc::new(Notify::new());
    let daemon = Daemon::new(loaded.config, config_path, shutdown.clone());
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!(error = %e, "cannot listen for Ctrl+C");
            std::future::pending::<()>().await;
        }
    };
    info!(version = wisp_core::VERSION, "wispd started");
    Server::new(listener, daemon, EventBus::new())
        .run(async {
            tokio::select! {
                () = shutdown.notified() => {}
                () = ctrl_c => {}
            }
        })
        .await;
    info!("wispd stopped");
    Ok(())
}
