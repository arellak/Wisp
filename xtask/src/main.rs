mod check;
mod roadmap;
mod util;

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
    /// Rewrite the issue list in the roadmap issue (#1) from GitHub
    RoadmapSync(roadmap::SyncArgs),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Check(args) => check::run(args),
        Command::RoadmapSync(args) => roadmap::run(args),
    }
}
