use std::process::ExitCode;

use clap::Parser;
use wisp_cli::{
    cli::Cli,
    output::{Painter, eprint, error_line},
    session,
};
use wisp_core::logging::{self, LevelFilter, LogApp, LogOptions};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let _log = logging::init(LogOptions {
        app: LogApp::Cli,
        dir: None,
        stderr: true,
        default_level: LevelFilter::ERROR,
    });
    match wisp_cli::run(cli).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprint(&error_line(
                Painter::ansi(),
                &format!("{error:#}"),
                session::hint(&error),
            ));
            ExitCode::FAILURE
        }
    }
}
