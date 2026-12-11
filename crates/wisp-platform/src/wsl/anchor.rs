use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{debug, warn};

use super::{DistroName, WslAction, WslError, cli, output::decode_output};
use crate::engine::{AgentIo, Anchor, AnchorExit};

/// The long-lived `wsl.exe` that runs wisp-agent and carries its control channel (ADR-011).
#[derive(Debug)]
pub struct WslAnchor {
    process: cli::Contained,
    exit: Option<AnchorExit>,
}

impl WslAnchor {
    pub fn spawn(
        distro: &DistroName,
        program: &str,
        args: &[String],
    ) -> Result<(Self, AgentIo), WslError> {
        let mut cmd = cli::exec_command(distro, program, args);
        cmd.stdin(std::process::Stdio::piped());
        let mut contained = cli::spawn(&mut cmd, WslAction::Spawn)?;
        let child = &mut contained.child;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.start_kill();
            return Err(WslError::spawn(
                WslAction::Spawn,
                std::io::Error::other("wsl.exe started without piped stdio"),
            ));
        };
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).split(b'\n');
                while let Ok(Some(line)) = lines.next_segment().await {
                    let line = decode_output(&line);
                    let line = line.trim();
                    if !line.is_empty() {
                        warn!(target: "wisp_agent", "{line}");
                    }
                }
            });
        }
        debug!(pid = child.id(), distro = %distro, "engine anchor started");
        let anchor = Self {
            process: contained,
            exit: None,
        };
        let io = AgentIo {
            to_agent: Box::new(stdin),
            from_agent: Box::new(stdout),
        };
        Ok((anchor, io))
    }

    pub fn id(&self) -> Option<u32> {
        self.process.child.id()
    }
}

impl Anchor for WslAnchor {
    async fn exited(&mut self) -> AnchorExit {
        if let Some(exit) = self.exit {
            return exit;
        }
        let exit = match self.process.child.wait().await {
            Ok(status) => AnchorExit {
                code: status.code(),
            },
            Err(e) => {
                warn!(error = %e, "cannot wait for the engine anchor");
                AnchorExit { code: None }
            }
        };
        self.exit = Some(exit);
        exit
    }

    async fn kill(&mut self) {
        if let Err(e) = self.process.child.kill().await {
            warn!(error = %e, "cannot kill the engine anchor");
        }
        self.exit.get_or_insert(AnchorExit { code: None });
    }
}
