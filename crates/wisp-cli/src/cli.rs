use clap::{Args, Parser, Subcommand};

use crate::logs::{Since, SourceFilter};

pub const LICENSE_LINE: &str = concat!("Licensed under ", env!("CARGO_PKG_LICENSE"));
pub const ATTRIBUTION_LINE: &str = "Based on Wisp by arellak (https://github.com/arellak/Wisp)";
const VERSION_TEXT: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\nLicensed under ",
    env!("CARGO_PKG_LICENSE"),
    "\nBased on Wisp by arellak (https://github.com/arellak/Wisp)",
);

#[derive(Debug, Parser)]
#[command(
    name = "wisp",
    version = VERSION_TEXT,
    about = "Wisp: a lightweight Docker engine for Windows",
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
    /// Talk to wispd under this control endpoint name instead of the per-user default
    #[arg(long, env = "WISP_IPC_ENDPOINT", hide = true, global = true)]
    pub endpoint: Option<String>,
    /// The Docker API pipe name wispd serves
    #[arg(long, env = "WISP_DOCKER_PIPE", hide = true, global = true)]
    pub docker_pipe: Option<String>,
    /// The WSL distro wispd manages
    #[arg(long, env = "WISP_DISTRO", hide = true, global = true)]
    pub distro: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Experimental isolated profile. Use "fast powershell" for the session integration.
    Fast {
        /// A Docker command, task prepare/run/prune, serve, or powershell
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Connect a stdio client to an explicitly enabled, pinned MCP container
    Mcp { id: String, image: String },
    /// Start the engine, and wispd first if it is not running
    Start,
    /// Stop the engine; wispd keeps running
    Stop,
    /// Stop and start the engine
    Restart,
    /// Show the state of wispd and the engine
    Status(StatusArgs),
    /// Show live CPU, memory, network and disk use of the engine and its containers
    Stats(StatsArgs),
    /// Show the logs of wispd and the engine
    Logs(LogsArgs),
    /// Check WSL, wispd, the engine and the docker setup
    Doctor(JsonArgs),
    /// Write a diagnostics zip with logs, settings and versions, secrets redacted
    #[command(alias = "diagnose")]
    Diag(JsonArgs),
    /// Show or switch the docker context
    #[command(subcommand)]
    Context(ContextCommand),
    /// Read or change Wisp's settings
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Start wispd at Windows login, minimized to the tray
    #[command(subcommand)]
    Autostart(AutostartCommand),
    /// Show, trim or compact the engine's disk
    #[command(subcommand)]
    Disk(DiskCommand),
    /// Show the versions of wisp and wispd
    Version(JsonArgs),
    /// Copy images, volumes and settings from Docker Desktop; shows the plan first
    Migrate(Box<crate::migrate::MigrateArgs>),
    /// Stop the engine and wispd
    Shutdown,
    /// Remove Wisp's engine distro, data, docker context, PATH entry and login entry; asks first
    Uninstall(crate::uninstall::UninstallArgs),
}

#[derive(Debug, Args)]
pub struct JsonArgs {
    /// Print machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Print machine-readable JSON
    #[arg(long)]
    pub json: bool,
    /// Keep the status on screen and update the resource use every 2 s
    #[arg(short, long, conflicts_with = "json")]
    pub watch: bool,
}

#[derive(Debug, Args)]
pub struct StatsArgs {
    /// Print one sample and exit
    #[arg(long)]
    pub no_stream: bool,
    /// Print JSON: one object per line, or one document with --no-stream
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct LogsArgs {
    /// Only the engine's lines (wisp-agent, containerd, dockerd)
    #[arg(long, conflicts_with = "daemon")]
    pub engine: bool,
    /// Only wispd's own lines
    #[arg(long)]
    pub daemon: bool,
    /// Keep printing new lines
    #[arg(short, long)]
    pub follow: bool,
    /// Only lines since this time: a duration such as 10m or 2h, or a UTC time such as 2026-12-11T10:00:00Z
    #[arg(long, value_parser = Since::parse)]
    pub since: Option<Since>,
    /// How many lines to print at most before following; 0 prints all
    #[arg(short = 'n', long, default_value_t = 200)]
    pub tail: usize,
}

impl LogsArgs {
    pub fn sources(&self) -> SourceFilter {
        match (self.engine, self.daemon) {
            (true, _) => SourceFilter::Engine,
            (_, true) => SourceFilter::Daemon,
            _ => SourceFilter::All,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum ContextCommand {
    /// Verify a separately managed Windows engine without switching Docker's current context
    Windows {
        /// A dedicated local pipe name, without a path
        #[arg(long, required_unless_present = "remove")]
        pipe: Option<String>,
        /// Create the wisp-windows context after verification
        #[arg(long)]
        save: bool,
        /// Remove the wisp-windows context this command created
        #[arg(long, conflicts_with_all = ["pipe", "save"])]
        remove: bool,
    },
    /// Make docker use a context; without a name, Wisp's `wisp` context
    Use {
        #[arg(default_value = wisp_engine::context::WISP_CONTEXT)]
        name: String,
    },
    /// Show the context docker uses
    Show(JsonArgs),
    /// Let docker find Wisp's compose and buildx through cliPluginsExtraDirs
    Plugins,
}

#[derive(Debug, Subcommand)]
pub enum DiskCommand {
    /// Show what the engine disk takes on the host, inside the engine and per Docker object type
    Usage(JsonArgs),
    /// Hand space freed inside the running engine back to Windows
    Trim(JsonArgs),
    /// Shrink the engine disk; a disk that is not sparse yet needs an engine stop, which asks first
    Compact(CompactArgs),
    /// Move the stopped engine disk to a new directory after wisp shutdown
    Move { dir: std::path::PathBuf },
}

#[derive(Debug, Args)]
pub struct CompactArgs {
    /// Print machine-readable JSON
    #[arg(long)]
    pub json: bool,
    /// Stop a running engine without asking
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub enum AutostartCommand {
    /// Register wispd under HKCU\...\Run and set general.start_at_login
    On(JsonArgs),
    /// Remove the login entry and clear general.start_at_login
    Off(JsonArgs),
    /// Show the login entry and whether Windows lets it run
    Status(JsonArgs),
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print machine policy for this process as JSON
    Policy,
    /// Edit a temporary copy in EDITOR or Notepad and validate it before saving
    Edit,
    /// Print a setting such as engine.idle_timeout, or all settings
    Get {
        key: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Change a setting, e.g. `wisp config set resources.memory_max 4GiB`
    Set { key: String, value: String },
    /// Preview a shared WSL setting. Use --apply to request interactive confirmation
    Wsl {
        key: String,
        value: String,
        #[arg(long)]
        apply: bool,
    },
    /// Print the path of config.toml
    Path,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn version_names_the_license_and_the_original_project() {
        let version = Cli::command().render_version();
        let lines: Vec<&str> = version.lines().collect();
        assert_eq!(
            lines,
            [
                concat!("wisp ", env!("CARGO_PKG_VERSION")),
                "Licensed under GPL-3.0-or-later",
                "Based on Wisp by arellak (https://github.com/arellak/Wisp)",
            ],
        );
        assert_eq!(LICENSE_LINE, lines[1]);
        assert_eq!(ATTRIBUTION_LINE, lines[2]);
    }

    #[test]
    fn logs_flags_pick_the_sources() {
        let cli =
            Cli::try_parse_from(["wisp", "logs", "--engine", "-f", "--since", "10m"]).unwrap();
        let Command::Logs(args) = cli.command else {
            panic!("not logs");
        };
        assert_eq!(args.sources(), SourceFilter::Engine);
        assert!(args.follow);
        assert!(args.since.is_some());
        assert!(Cli::try_parse_from(["wisp", "logs", "--engine", "--daemon"]).is_err());
    }

    #[test]
    fn disk_subcommands_parse() {
        let cli = Cli::try_parse_from(["wisp", "disk", "usage", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Disk(DiskCommand::Usage(JsonArgs { json: true })),
        ));
        let cli = Cli::try_parse_from(["wisp", "disk", "move", r"D:\Wisp Data"]).unwrap();
        assert!(
            matches!(cli.command, Command::Disk(DiskCommand::Move { dir }) if dir == std::path::Path::new(r"D:\Wisp Data")),
        );
        assert!(Cli::try_parse_from(["wisp", "disk", "move"]).is_err());
        for action in ["trim", "compact"] {
            assert!(Cli::try_parse_from(["wisp", "disk", action]).is_ok());
        }
        let cli = Cli::try_parse_from(["wisp", "disk", "compact", "--yes"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Disk(DiskCommand::Compact(CompactArgs {
                yes: true,
                json: false,
            })),
        ));
        assert!(Cli::try_parse_from(["wisp", "disk"]).is_err());
    }

    #[test]
    fn stats_and_status_watch_parse() {
        let cli = Cli::try_parse_from(["wisp", "stats", "--no-stream", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Stats(StatsArgs {
                no_stream: true,
                json: true,
            }),
        ));
        let cli = Cli::try_parse_from(["wisp", "status", "-w"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Status(StatusArgs { watch: true, .. }),
        ));
        assert!(Cli::try_parse_from(["wisp", "status", "--watch", "--json"]).is_err());
    }

    #[test]
    fn autostart_subcommands_parse() {
        let cli = Cli::try_parse_from(["wisp", "autostart", "status", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Autostart(AutostartCommand::Status(JsonArgs { json: true })),
        ));
        for action in ["on", "off"] {
            assert!(Cli::try_parse_from(["wisp", "autostart", action]).is_ok());
        }
        assert!(Cli::try_parse_from(["wisp", "autostart"]).is_err());
    }

    #[test]
    fn diag_has_a_long_alias() {
        for name in ["diag", "diagnose"] {
            let cli = Cli::try_parse_from(["wisp", name, "--json"]).unwrap();
            assert!(matches!(
                cli.command,
                Command::Diag(JsonArgs { json: true }),
            ));
        }
    }

    #[test]
    fn uninstall_flags_parse() {
        let cli = Cli::try_parse_from(["wisp", "uninstall", "--keep-data", "--yes"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Uninstall(crate::uninstall::UninstallArgs {
                keep_data: true,
                yes: true,
            }),
        ));
        let cli = Cli::try_parse_from(["wisp", "uninstall"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Uninstall(crate::uninstall::UninstallArgs {
                keep_data: false,
                yes: false,
            }),
        ));
    }

    #[test]
    fn context_use_defaults_to_wisp() {
        let cli = Cli::try_parse_from(["wisp", "context", "use"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Context(ContextCommand::Use { name }) if name == "wisp",
        ));
    }
}
