use anyhow::Context as _;
use wisp_core::{ErrorCode, HasErrorCode, Paths};
use wisp_ipc::{
    Client, ClientError, Connected, DEFAULT_DOCKER_PIPE, DaemonLauncher, Endpoint, LaunchError,
    PeerInfo, launcher::LAUNCH_WAIT,
};
use wisp_platform::wsl::DistroName;

use crate::{
    cli::Cli,
    output::{Painter, Tone, eprint},
};

pub const CLIENT_NAME: &str = "wisp-cli";

/// Where wispd, its Docker pipe and its distro are; the hidden flags point the CLI at a
/// test instance.
#[derive(Debug, Clone)]
pub struct Session {
    pub endpoint: Endpoint,
    pub endpoint_name: Option<String>,
    pub docker_pipe: String,
    pub distro: DistroName,
    pub paths: Paths,
}

impl Session {
    pub fn from_cli(cli: &Cli) -> anyhow::Result<Self> {
        let endpoint = match &cli.endpoint {
            Some(name) => Endpoint::named(name)?,
            None => Endpoint::for_current_user()?,
        };
        let distro = match &cli.distro {
            Some(name) => DistroName::new(name)?,
            None => DistroName::default(),
        };
        Ok(Self {
            endpoint,
            endpoint_name: cli.endpoint.clone(),
            docker_pipe: cli
                .docker_pipe
                .clone()
                .unwrap_or_else(|| DEFAULT_DOCKER_PIPE.to_owned()),
            distro,
            paths: Paths::from_env().context("cannot locate Wisp's directories")?,
        })
    }

    /// `None` when wispd is not running.
    pub async fn connect(&self) -> Result<Option<Client>, ClientError> {
        match Client::connect(&self.endpoint, PeerInfo::new(CLIENT_NAME)).await {
            Ok(client) => Ok(Some(client)),
            Err(ClientError::Unavailable { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn connect_or_launch(&self) -> Result<Client, LaunchError> {
        let launcher = DaemonLauncher::next_to_current_exe(self.endpoint_name.clone());
        let (client, connected) = wisp_ipc::connect_or_launch(
            &self.endpoint,
            PeerInfo::new(CLIENT_NAME),
            launcher.as_ref(),
            LAUNCH_WAIT,
        )
        .await?;
        if connected == Connected::Launched {
            eprint(&format!(
                "{}\n",
                Painter::ansi().paint(Tone::Dim, "Started wispd."),
            ));
        }
        Ok(client)
    }
}

/// What to tell the user next for an error from wispd or the CLI itself.
pub fn hint(error: &anyhow::Error) -> Option<&'static str> {
    if let Some(e) = error.downcast_ref::<ClientError>() {
        return hint_for_code(e.code());
    }
    match error.downcast_ref::<LaunchError>()? {
        LaunchError::NoDaemon => Some("Reinstall Wisp, or start wispd yourself."),
        other => hint_for_code(other.code()),
    }
}

pub fn hint_for_code(code: ErrorCode) -> Option<&'static str> {
    match code {
        ErrorCode::IpcUnavailable => Some("Run `wisp start` to start wispd."),
        ErrorCode::IpcVersionMismatch => {
            Some("wisp and wispd come from different Wisp versions; reinstall Wisp.")
        }
        ErrorCode::IpcTimeout => Some("wispd is busy or hangs; see `wisp logs --daemon`."),
        ErrorCode::PermissionDenied => Some(
            "The control pipe belongs to another account. Sign out other sessions that run Wisp.",
        ),
        ErrorCode::EngineFailed | ErrorCode::EngineStartTimeout | ErrorCode::AgentProtocol => {
            Some("See `wisp logs --engine`, and run `wisp doctor`.")
        }
        ErrorCode::WslMissing
        | ErrorCode::WslTooOld
        | ErrorCode::VirtualizationDisabled
        | ErrorCode::DistroMissing
        | ErrorCode::Conflict => Some("Run `wisp doctor` for details."),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_daemon_hints_at_start() {
        let error = anyhow::Error::new(ClientError::Disconnected);
        assert_eq!(hint(&error), Some("Run `wisp start` to start wispd."));
        assert_eq!(hint(&anyhow::anyhow!("other")), None);
    }
}
