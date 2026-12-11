//! Starting wispd on demand from the GUI and the CLI (ADR-003): a hidden, detached process,
//! then polling the control endpoint until it answers.

use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use tokio::time::{Instant, sleep};
use tracing::debug;
use wisp_core::{ErrorCode, HasErrorCode};

use crate::{Client, ClientError, Endpoint, PeerInfo};

#[cfg(windows)]
const DAEMON_EXE: &str = "wispd.exe";
#[cfg(not(windows))]
const DAEMON_EXE: &str = "wispd";

pub const LAUNCH_WAIT: Duration = Duration::from_secs(10);
const LAUNCH_POLL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonLauncher {
    program: PathBuf,
    endpoint: Option<String>,
}

impl DaemonLauncher {
    pub fn new(program: PathBuf, endpoint: Option<String>) -> Self {
        Self { program, endpoint }
    }

    pub fn next_to(exe_dir: &Path, endpoint: Option<String>) -> Option<Self> {
        let program = exe_dir.join(DAEMON_EXE);
        program.is_file().then(|| Self::new(program, endpoint))
    }

    /// The wispd installed next to the running executable.
    pub fn next_to_current_exe(endpoint: Option<String>) -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        Self::next_to(exe.parent()?, endpoint)
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn launch(&self) -> io::Result<()> {
        let mut command = Command::new(&self.program);
        if let Some(endpoint) = &self.endpoint {
            command.args(["--endpoint", endpoint]);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detach(&mut command);
        command.spawn().map(drop)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("wispd is not running, and there is no {DAEMON_EXE} next to this program to start")]
    NoDaemon,
    #[error("cannot start {}: {source}", program.display())]
    Spawn {
        program: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl HasErrorCode for LaunchError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Client(e) => e.code(),
            Self::NoDaemon => ErrorCode::IpcUnavailable,
            Self::Spawn { .. } => ErrorCode::Io,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connected {
    AlreadyRunning,
    Launched,
}

/// Connects to wispd and starts it first when it is not running.
pub async fn connect_or_launch(
    endpoint: &Endpoint,
    peer: PeerInfo,
    launcher: Option<&DaemonLauncher>,
    wait: Duration,
) -> Result<(Client, Connected), LaunchError> {
    match Client::connect(endpoint, peer.clone()).await {
        Ok(client) => return Ok((client, Connected::AlreadyRunning)),
        Err(ClientError::Unavailable { .. }) => {}
        Err(e) => return Err(e.into()),
    }
    let launcher = launcher.ok_or(LaunchError::NoDaemon)?;
    launcher.launch().map_err(|source| LaunchError::Spawn {
        program: launcher.program.clone(),
        source,
    })?;
    let deadline = Instant::now() + wait;
    loop {
        sleep(LAUNCH_POLL).await;
        match Client::connect(endpoint, peer.clone()).await {
            Ok(client) => return Ok((client, Connected::Launched)),
            Err(e @ ClientError::Unavailable { .. }) if Instant::now() < deadline => {
                debug!(error = %e, "waiting for wispd");
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(windows)]
fn detach(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(windows))]
fn detach(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_daemon_next_to_the_app() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(DaemonLauncher::next_to(dir.path(), None), None);

        std::fs::write(dir.path().join(DAEMON_EXE), b"").unwrap();
        let launcher = DaemonLauncher::next_to(dir.path(), Some("wisp-test-x".to_owned())).unwrap();
        assert_eq!(launcher.program(), dir.path().join(DAEMON_EXE));
    }

    #[tokio::test]
    async fn without_a_launcher_a_missing_daemon_is_reported() {
        let endpoint =
            Endpoint::named(&format!("wisp-test-launch-{}", std::process::id())).unwrap();
        let err = connect_or_launch(&endpoint, PeerInfo::new("test"), None, LAUNCH_WAIT)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, LaunchError::NoDaemon), "{err}");
        assert_eq!(err.code(), ErrorCode::IpcUnavailable);
    }

    #[tokio::test]
    async fn a_launcher_that_cannot_spawn_is_reported() {
        let endpoint =
            Endpoint::named(&format!("wisp-test-launch-spawn-{}", std::process::id())).unwrap();
        let launcher = DaemonLauncher::new(PathBuf::from("does-not-exist-wispd"), None);
        let err = connect_or_launch(
            &endpoint,
            PeerInfo::new("test"),
            Some(&launcher),
            LAUNCH_WAIT,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, LaunchError::Spawn { .. }), "{err}");
    }
}
