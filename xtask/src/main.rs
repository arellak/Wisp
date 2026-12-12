mod agent_acceptance;
mod arch;
mod bench;
mod check;
mod commas;
mod distro;
mod download;
mod fetch_cli;
mod integration;
mod package;
mod release;
mod roadmap;
mod uninstall_check;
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
    /// Run the local checks: fmt, trailing commas, clippy, tests, cargo-deny
    Check(check::CheckArgs),
    /// List multi-line macro calls without a trailing comma, or add the commas with --fix
    Commas(commas::CommasArgs),
    /// Build the `wisp` WSL distro tarball from distro/versions.toml into dist/
    BuildDistro(distro::BuildDistroArgs),
    /// Rewrite the issue list in the roadmap issue (#1) from GitHub
    RoadmapSync(roadmap::SyncArgs),
    /// Download the pinned docker CLI bundle from cli/versions.toml into dist/
    FetchCli(fetch_cli::FetchCliArgs),
    /// Run wisp-agent in a throwaway wisp-test-agent distro and check GH-23's acceptance criteria
    AgentAcceptance(agent_acceptance::AgentAcceptanceArgs),
    /// Measure Wisp or Docker Desktop in the ADR-009 scenarios and write target/bench/
    Bench(bench::BenchArgs),
    /// Build the per-user MSI into dist/ and validate it without installing it
    #[command(alias = "dist")]
    Package(package::PackageArgs),
    /// Report the Wisp distro, registry entries, PATH entries and files an uninstall left; read-only
    UninstallCheck(uninstall_check::UninstallCheckArgs),
    /// Create the update signing key pair in a directory outside the repository
    ReleaseKeygen(release::KeygenArgs),
    /// Write the signed update manifest (latest.json and latest.json.sig) next to the MSI
    ReleaseManifest(release::ManifestArgs),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Check(args) => check::run(args),
        Command::Commas(args) => commas::run(args),
        Command::BuildDistro(args) => distro::run(args),
        Command::RoadmapSync(args) => roadmap::run(args),
        Command::FetchCli(args) => fetch_cli::run(args),
        Command::AgentAcceptance(args) => agent_acceptance::run(args),
        Command::Package(args) => package::run(args),
        Command::UninstallCheck(args) => uninstall_check::run(args),
        Command::Bench(args) => bench::run(args),
        Command::ReleaseKeygen(args) => release::keygen(args),
        Command::ReleaseManifest(args) => release::manifest(args),
    }
}
