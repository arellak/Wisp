use std::time::Duration;

use tokio::sync::watch;
use tracing::{info, warn};
use wisp_core::{Config, EngineState};
use wisp_engine::relay::StartPolicy;
use wisp_platform::wsl::{DistroName, MountRoot, SharedHostPaths, cli};

/// Room for an install or upgrade on top of `engine.start_timeout`.
const INSTALL_ALLOWANCE: Duration = Duration::from_secs(120);

pub fn start_policy(config: &Config) -> StartPolicy {
    StartPolicy {
        lazy_start: config.engine.lazy_start,
        start_timeout: config.engine.start_timeout,
        install_allowance: INSTALL_ALLOWANCE,
    }
}

/// Reads the automount root from the distro's `/etc/wsl.conf` whenever the engine is running.
pub async fn follow_mount_root(
    mut states: watch::Receiver<EngineState>,
    distro: DistroName,
    paths: SharedHostPaths,
) {
    loop {
        if *states.borrow_and_update() == EngineState::Running {
            // The distro may stop while cat is blocked. Drop the capture and its job before
            // handling the new state, rather than waiting out the WSL command timeout.
            let output = tokio::select! {
                biased;
                changed = states.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                output = cli::exec(&distro, "/bin/cat", &["/etc/wsl.conf"]) => output,
            };
            match output {
                Ok(text) => match MountRoot::from_wsl_conf(&text) {
                    Ok(root) => {
                        info!(root = %root, "drive mount root");
                        paths.set_root(root);
                    }
                    Err(e) => warn!(error = %e, "keeping the previous drive mount root"),
                },
                Err(e) => warn!(error = %e, "cannot read /etc/wsl.conf from the engine distro"),
            }
        }
        if states.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(windows)]
pub async fn serve_pipe<U: wisp_engine::relay::Upstream>(
    mut listener: wisp_ipc::docker_pipe::DockerPipeListener,
    relay: std::sync::Arc<wisp_engine::relay::Relay<U>>,
    wsl_client: bool,
) {
    info!(pipe = listener.name(), "serving the Docker API");
    loop {
        match listener.accept().await {
            Ok(client) => {
                let pid = wisp_platform::probe::pipe_client_pid(&client)
                    .inspect_err(
                        |e| tracing::debug!(error = %e, "cannot read a Docker API client's pid"),
                    )
                    .ok();
                let relay = relay.clone();
                tokio::spawn(async move {
                    relay
                        .serve_from(client, wisp_engine::relay::Origin { pid, wsl_client })
                        .await;
                });
            }
            Err(e) => {
                warn!(error = %e, "cannot accept a Docker API client");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_policy_follows_the_config() {
        let mut config = Config::default();
        config.engine.lazy_start = false;
        config.engine.start_timeout = Duration::from_secs(30);
        assert_eq!(
            start_policy(&config),
            StartPolicy {
                lazy_start: false,
                start_timeout: Duration::from_secs(30),
                install_allowance: INSTALL_ALLOWANCE,
            },
        );
    }
}
