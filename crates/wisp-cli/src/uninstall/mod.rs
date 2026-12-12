//! `wisp uninstall` (GH-61): removes what Wisp added to this Windows account. The MSI runs it
//! with `--keep-data --yes` when Wisp is removed in Settings > Apps.

mod data;
mod host;
mod render;
mod steps;
#[cfg(test)]
mod tests;

use std::io::{BufRead as _, IsTerminal as _};

use clap::Args;
use wisp_engine::context;
use wisp_platform::{
    autostart::{RunValueName, UserRunKey},
    user_path::UserPathKey,
    wsl,
};

use crate::{
    output::{Painter, Tone, print},
    session::Session,
};
use host::SystemHost;
pub use render::Plan;
pub use steps::Options;

pub const CONFIRMATION: &str = "UNINSTALL WISP";

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// Keep the engine distro with its images, containers and volumes, and Wisp's settings and logs
    #[arg(long)]
    pub keep_data: bool,
    /// Do not ask for confirmation
    #[arg(short, long)]
    pub yes: bool,
}

pub fn confirmed(answer: &str) -> bool {
    answer.trim() == CONFIRMATION
}

fn ask(painter: Painter) -> anyhow::Result<bool> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        anyhow::bail!("uninstalling needs confirmation; pass --yes to confirm");
    }
    print(&format!(
        "Type {} to continue: ",
        painter.paint(Tone::Bold, CONFIRMATION),
    ));
    let mut answer = String::new();
    stdin.lock().read_line(&mut answer)?;
    Ok(confirmed(&answer))
}

pub async fn run(session: &Session, args: &UninstallArgs) -> anyhow::Result<u8> {
    let painter = Painter::ansi();
    let host = SystemHost {
        session: session.clone(),
        run_key: UserRunKey,
        run_value: RunValueName::from_env()?,
        path_key: UserPathKey,
        docker_config: context::docker_config_dir()?,
        install_dir: wsl::install_dir(&session.paths, &session.distro).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "cannot read the engine disk location");
            session.paths.distro_dir()
        }),
    };
    let plan = Plan {
        distro: session.distro.to_string(),
        bin_dir: session.paths.bin_dir(),
        data_dir: session.paths.data_dir.clone(),
        config_dir: session.paths.config_dir.clone(),
        docker_config: host.docker_config.clone(),
        keep_data: args.keep_data,
    };
    print(&render::plan(&plan, painter));
    if !args.yes && !ask(painter)? {
        print("Nothing was changed.\n");
        return Ok(1);
    }
    let report = steps::uninstall(
        &host,
        Options {
            keep_data: args.keep_data,
        },
    )
    .await;
    print(&render::report(&report, &plan, painter));
    Ok(if report.succeeded() { 0 } else { 1 })
}
