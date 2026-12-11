use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{info, warn};
use wisp_doctor::{
    Report, Target,
    bundle::{self, Bundle},
    checks::{evaluate, is_docker_desktop_process},
    gather,
};
use wisp_engine::context::{self, EnvOverrides, WISP_CONTEXT};
use wisp_platform::probe;

use crate::{
    services::{Sink, Update},
    state::troubleshoot::{Fixes, fixes},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TroubleshootCommand {
    RunChecks,
    CreateBundle,
    /// Create the `wisp` docker context if needed and make docker use it, then check again.
    UseWispContext,
    /// Look for a running Docker Desktop, for the dashboard's coexistence warning (#12).
    ProbeDockerDesktop,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TroubleshootUpdate {
    Checking,
    Checked { report: Box<Report>, fixes: Fixes },
    Bundling,
    Bundled(Result<Bundle, String>),
    DockerDesktop(Vec<String>),
}

/// Runs the doctor checks and writes diagnostics bundles. Works without wispd: that is when
/// the checks matter most.
pub async fn run(target: Target, mut commands: UnboundedReceiver<TroubleshootCommand>, sink: Sink) {
    while let Some(command) = commands.recv().await {
        match command {
            TroubleshootCommand::RunChecks => check(&target, &sink).await,
            TroubleshootCommand::CreateBundle => {
                sink(Update::Troubleshoot(TroubleshootUpdate::Bundling));
                let bundle = bundle::create(&target).await.map_err(|e| e.to_string());
                match &bundle {
                    Ok(bundle) => {
                        info!(path = %bundle.path.display(), "wrote a diagnostics bundle")
                    }
                    Err(error) => warn!(error = %error, "cannot write a diagnostics bundle"),
                }
                sink(Update::Troubleshoot(TroubleshootUpdate::Bundled(bundle)));
            }
            TroubleshootCommand::UseWispContext => {
                if let Err(error) = use_wisp_context() {
                    warn!(error = %error, "cannot switch the docker context");
                }
                check(&target, &sink).await;
            }
            TroubleshootCommand::ProbeDockerDesktop => {
                sink(Update::Troubleshoot(TroubleshootUpdate::DockerDesktop(
                    docker_desktop_processes(),
                )));
            }
        }
    }
}

async fn check(target: &Target, sink: &Sink) {
    sink(Update::Troubleshoot(TroubleshootUpdate::Checking));
    let facts = gather(target).await;
    let report = Report::new(evaluate(&facts));
    sink(Update::Troubleshoot(TroubleshootUpdate::Checked {
        fixes: fixes(&facts),
        report: Box::new(report),
    }));
}

fn use_wisp_context() -> Result<(), context::ContextError> {
    let dir = context::docker_config_dir()?;
    context::ensure_wisp_context(&dir)?;
    context::use_context(&dir, WISP_CONTEXT, &EnvOverrides::from_process())?;
    info!("docker uses the wisp context now");
    Ok(())
}

pub fn docker_desktop_processes() -> Vec<String> {
    let mut running: Vec<String> = probe::processes()
        .unwrap_or_default()
        .into_iter()
        .map(|process| process.name)
        .filter(|name| is_docker_desktop_process(name))
        .collect();
    running.sort();
    running.dedup();
    running
}
