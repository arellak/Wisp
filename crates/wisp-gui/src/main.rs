#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use wisp_core::{
    Paths,
    logging::{self, LevelFilter, LogApp, LogOptions},
};
use wisp_gui::app::{self, Options};
use wisp_ipc::{GuiPage, docker_pipe::DEFAULT_DOCKER_PIPE};
use wisp_platform::wsl::DistroName;

#[derive(Parser)]
#[command(version, about = "Wisp desktop app")]
struct Args {
    /// Connect to wispd under this control endpoint name instead of the per-user default
    #[arg(long, env = "WISP_IPC_ENDPOINT", hide = true)]
    endpoint: Option<String>,
    /// Read Docker resources from \\.\pipe\<name> instead of wisp_engine
    #[arg(long, env = "WISP_DOCKER_PIPE", default_value = DEFAULT_DOCKER_PIPE, hide = true)]
    docker_pipe: String,
    /// The WSL distro wispd manages, for the health checks
    #[arg(long, env = "WISP_DISTRO", hide = true)]
    distro: Option<String>,
    /// Do not start wispd when it is not running
    #[arg(long)]
    no_start_daemon: bool,
    #[arg(long, hide = true)]
    scheduled_backups: bool,
    /// Open this page: dashboard, containers, compose, images, volumes, networks, settings or
    /// troubleshoot
    #[arg(long)]
    page: Option<GuiPage>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    wisp_platform::machine_policy::install()?;
    let paths = Paths::from_env()?;
    let _ = wisp_platform::working_dir::leave_exe_dir();
    if args.scheduled_backups {
        if args.endpoint.is_some()
            || args.distro.is_some()
            || args.docker_pipe != DEFAULT_DOCKER_PIPE
            || std::env::var_os("WISP_HOME").is_some()
        {
            anyhow::bail!("scheduled backups require the standard Wisp instance");
        }
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(wisp_gui::services::backups::run(&paths.state_dir()))
            .map_err(Into::into);
    }
    let distro = match &args.distro {
        Some(name) => DistroName::new(name)?,
        None => DistroName::default(),
    };
    let _log = logging::init(LogOptions {
        app: LogApp::Gui,
        dir: Some(paths.logs_dir()),
        stderr: cfg!(debug_assertions),
        default_level: LevelFilter::INFO,
    })?;
    app::run(Options {
        paths,
        endpoint: args.endpoint,
        docker_pipe: args.docker_pipe,
        start_daemon: !args.no_start_daemon,
        page: args.page,
        distro,
    })?;
    Ok(())
}
