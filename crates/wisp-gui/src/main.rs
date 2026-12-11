#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use wisp_core::{
    Paths,
    logging::{self, LevelFilter, LogApp, LogOptions},
};
use wisp_gui::app::{self, Options};

#[derive(Parser)]
#[command(version, about = "Wisp desktop app")]
struct Args {
    /// Connect to wispd under this control endpoint name instead of the per-user default
    #[arg(long, env = "WISP_IPC_ENDPOINT", hide = true)]
    endpoint: Option<String>,
    /// Do not start wispd when it is not running
    #[arg(long)]
    no_start_daemon: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let paths = Paths::from_env()?;
    let _log = logging::init(LogOptions {
        app: LogApp::Gui,
        dir: Some(paths.logs_dir()),
        stderr: cfg!(debug_assertions),
        default_level: LevelFilter::INFO,
    })?;
    app::run(Options {
        paths,
        endpoint: args.endpoint,
        start_daemon: !args.no_start_daemon,
    })?;
    Ok(())
}
