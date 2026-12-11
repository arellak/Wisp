mod daemon;

use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use clap::Parser;
use tokio::sync::{Notify, watch};
use tracing::{info, warn};
use wisp_core::{
    Config, EngineState, Paths,
    logging::{self, LevelFilter, LogApp, LogOptions},
};
use wisp_ipc::{Client, Endpoint, EventBus, Instance, Listener, PeerInfo, Server};
use wisp_platform::{
    EngineHost,
    engine::{AgentSettings, CarrierConnector, Supervisor, Timeouts},
    wsl::{DistroName, WslBackend, WslBackendConfig},
};

use crate::daemon::{Daemon, publish_engine_states};

#[derive(Parser)]
#[command(version, about = "Wisp host daemon")]
struct Args {
    /// Ask an already running wispd to show its window
    #[arg(long)]
    show: bool,
    /// Serve the control endpoint under this name instead of the per-user default
    #[arg(long, env = "WISP_IPC_ENDPOINT", hide = true)]
    endpoint: Option<String>,
    /// Manage this WSL distro instead of `wisp`; must be a disposable `wisp-test-*` distro
    #[arg(long, env = "WISP_DISTRO", hide = true)]
    distro: Option<String>,
    /// Install the engine from this distro tarball instead of the bundled one
    #[arg(long, env = "WISP_DISTRO_BUNDLE", hide = true)]
    distro_bundle: Option<PathBuf>,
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
        Instance::Primary(listener) => serve(listener, &paths, &args).await,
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

fn backend_config(paths: &Paths, args: &Args) -> anyhow::Result<WslBackendConfig> {
    let distro = match &args.distro {
        Some(name) => DistroName::new(name)?,
        None => DistroName::default(),
    };
    let mut config = WslBackendConfig::new(distro, paths);
    if let Some(bundle) = &args.distro_bundle {
        config.bundle = std::path::absolute(bundle)?;
    }
    Ok(config)
}

async fn serve(listener: Listener, paths: &Paths, args: &Args) -> anyhow::Result<()> {
    let config_path = paths.config_file();
    let loaded = Config::load(&config_path)?;
    for key in &loaded.unknown_keys {
        warn!(key, "ignoring unknown config key");
    }
    let timeouts = Timeouts {
        ready: loaded.config.engine.start_timeout,
        ..Timeouts::default()
    };
    let config = Arc::new(watch::Sender::new(loaded.config));
    let connector = CarrierConnector::with_source({
        let config = config.subscribe();
        move || AgentSettings::from_config(&config.borrow())
    });
    let backend = WslBackend::new(backend_config(paths, args)?, connector);
    let engine = Arc::new(Supervisor::new(backend, timeouts));
    let events = EventBus::new();
    let publisher = publish_engine_states(engine.subscribe(), events.clone());
    tokio::spawn({
        let engine = engine.clone();
        async move {
            let state = engine.refresh().await;
            info!(state = %state, "engine state detected");
        }
    });
    let shutdown = Arc::new(Notify::new());
    let daemon = Daemon::new(engine.clone(), config, config_path, shutdown.clone());
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!(error = %e, "cannot listen for Ctrl+C");
            std::future::pending::<()>().await;
        }
    };
    info!(version = wisp_core::VERSION, "wispd started");
    Server::new(listener, daemon, events)
        .run(async {
            tokio::select! {
                () = shutdown.notified() => {}
                () = ctrl_c => {}
            }
        })
        .await;
    if matches!(
        engine.state(),
        EngineState::Starting | EngineState::Running | EngineState::Stopping,
    ) && let Err(e) = engine.stop().await
    {
        warn!(error = %e, "engine did not stop cleanly");
    }
    publisher.abort();
    info!("wispd stopped");
    Ok(())
}
