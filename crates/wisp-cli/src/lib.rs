pub mod autostart;
pub mod cli;
pub mod config;
pub mod context;
pub mod diag;
pub mod disk;
pub mod doctor;
mod edit;
pub mod engine;
mod fast;
pub mod logs;
mod mcp;
pub mod migrate;
pub mod output;
pub mod session;
pub mod stats;
pub mod status;
pub mod uninstall;
mod windows_context;

pub use wisp_doctor::docker_api;

use cli::{AutostartCommand, Cli, Command, ConfigCommand, ContextCommand, LogsArgs};
use engine::EngineAction;
use output::{Painter, print, print_json};
use session::Session;

/// Runs one command and returns the process exit code.
pub async fn run(cli: Cli) -> anyhow::Result<u8> {
    wisp_platform::machine_policy::install()?;
    let session = Session::from_cli(&cli)?;
    match cli.command {
        Command::Fast { args } => return fast::run(&session, args).await,
        Command::Mcp { id, image } => return mcp::run(&session, &id, &image),
        Command::Start => engine::run(&session, EngineAction::Start).await?,
        Command::Stop => engine::run(&session, EngineAction::Stop).await?,
        Command::Restart => engine::run(&session, EngineAction::Restart).await?,
        Command::Shutdown => engine::shutdown(&session).await?,
        Command::Status(args) if args.watch => status::watch(&session).await?,
        Command::Status(args) => {
            let report = status::gather(&session).await;
            if args.json {
                print_json(&report)?;
            } else {
                print(&status::render(&report, Painter::ansi()));
            }
        }
        Command::Stats(args) => stats::run(&session, &args).await?,
        Command::Logs(args) => logs(&session, &args)?,
        Command::Doctor(args) => return doctor::run(&session, args.json).await,
        Command::Diag(args) => diag::run(&session, args.json).await?,
        Command::Context(ContextCommand::Use { name }) => context::use_context(&name)?,
        Command::Context(ContextCommand::Show(args)) => context::show(args.json)?,
        Command::Context(ContextCommand::Windows { remove: true, .. }) => {
            windows_context::remove()?;
        }
        Command::Context(ContextCommand::Windows { pipe, save, .. }) => {
            let pipe = pipe.unwrap_or_default();
            windows_context::run(&session.docker_pipe, &pipe, save).await?;
        }
        Command::Context(ContextCommand::Plugins) => context::plugins(&session.paths)?,
        Command::Config(ConfigCommand::Get { key, json }) => {
            config::run_get(&session, key.as_deref(), json).await?;
        }
        Command::Config(ConfigCommand::Set { key, value }) => {
            config::run_set(&session, &key, &value).await?;
        }
        Command::Config(ConfigCommand::Wsl { key, value, apply }) => {
            config::run_wsl(&session, &key, &value, apply)?;
        }
        Command::Config(ConfigCommand::Edit) => edit::run(&session).await?,
        Command::Config(ConfigCommand::Policy) => print_json(&wisp_core::policy::current())?,
        Command::Config(ConfigCommand::Path) => config::run_path(&session),
        Command::Autostart(AutostartCommand::On(args)) => {
            autostart::on(&session, args.json).await?
        }
        Command::Autostart(AutostartCommand::Off(args)) => {
            autostart::off(&session, args.json).await?;
        }
        Command::Autostart(AutostartCommand::Status(args)) => {
            autostart::status(&session, args.json).await?;
        }
        Command::Disk(command) => disk::run(&session, command).await?,
        Command::Version(args) => engine::version(&session, args.json).await?,
        Command::Migrate(args) => return migrate::run(&session, *args).await,
        Command::Uninstall(args) => return uninstall::run(&session, &args).await,
    }
    Ok(0)
}

fn logs(session: &Session, args: &LogsArgs) -> anyhow::Result<()> {
    let dir = session.paths.logs_dir();
    let mut filter = logs::LineFilter::new(args.sources(), args.since);
    let files = logs::log_files(&dir)?;
    if files.is_empty() {
        output::eprint(&format!("No wispd logs in {} yet.\n", dir.display()));
    }
    let tail = logs::tail_lines(&files, &mut filter, args.tail, args.follow)?;
    let mut text = String::new();
    for line in tail.lines {
        text.push_str(&line);
        text.push('\n');
    }
    print(&text);
    if args.follow {
        logs::follow(&dir, tail.end, filter, |line| print(&format!("{line}\n")))?;
    }
    Ok(())
}
