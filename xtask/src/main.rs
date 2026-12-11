mod check;
mod distro;
mod download;
mod fetch_cli;
mod roadmap;
mod util;
mod wsl;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask", about = "Repository tasks for Wisp")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the local checks: fmt, clippy, tests, cargo-deny
    Check(check::CheckArgs),
    /// Build the `wisp` WSL distro tarball from distro/versions.toml into dist/
    BuildDistro(distro::BuildDistroArgs),
    /// Rewrite the issue list in the roadmap issue (#1) from GitHub
    RoadmapSync(roadmap::SyncArgs),
    /// Download the pinned docker CLI bundle from cli/versions.toml into dist/
    FetchCli(fetch_cli::FetchCliArgs),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Check(args) => check::run(args),
        Command::BuildDistro(args) => distro::run(args),
        Command::RoadmapSync(args) => roadmap::run(args),
        Command::FetchCli(args) => fetch_cli::run(args),
    }
}
