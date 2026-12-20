//! Check the installed release on the same stdio carrier that will run the
//! agent. Even an old image can run the probe. It receives no engine config.

use std::{future::Future, io, time::Duration};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::{WslAction, WslAnchor, WslBackendConfig, WslError};
use crate::engine::{AgentConnector, AgentIo, Anchor, HostError, ParkedLaunch, Release};

#[cfg(test)]
mod tests;

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const RESUME_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RELEASE: usize = 16 * 1024;
const TRAILER: &[u8] = b"\nWISP-WAIT\n";

// Keep all paths and arguments out of shell syntax. A fixed-size header limit
// plus a byte count lets us copy the release verbatim, including its last LF.
// Drop/EOF in the parked state cannot fall through to exec.
const GATE: &str = r#"set -eu
file=/etc/wisp-release
if [ -f "$file" ]; then
    size=$(/bin/busybox wc -c < "$file")
    printf 'WISP-RELEASE %s\n' "$size"
    /bin/busybox cat "$file"
else
    printf 'WISP-RELEASE 0\n'
fi
printf '\nWISP-WAIT\n'
IFS= read -r gate
[ "$gate" = 1 ] || exit 1
exec "$@""#;

fn gate_args(config: &WslBackendConfig) -> Vec<String> {
    let mut args = vec![
        "-c".to_owned(),
        GATE.to_owned(),
        "wisp-release".to_owned(), // sh's $0
        config.agent_program.clone(),
    ];
    args.extend(config.launch_args());
    args
}

pub(super) async fn launch<'a, C: AgentConnector>(
    config: &WslBackendConfig,
    connector: &'a C,
) -> Result<ParkedLaunch<'a, C::Link, WslAnchor>, HostError> {
    let (mut anchor, mut io) = WslAnchor::spawn(&config.distro, "/bin/sh", &gate_args(config))?;
    let release = match bounded(PROBE_TIMEOUT, read_release(&mut io)).await {
        Ok(release) => release,
        Err(error) => {
            anchor.kill().await;
            return Err(error.into());
        }
    };
    Ok(ParkedLaunch {
        release,
        anchor,
        resume: Box::pin(async move {
            bounded(RESUME_TIMEOUT, resume(&mut io)).await?;
            Ok(connector.connect(io))
        }),
    })
}

async fn bounded<T>(
    after: Duration,
    operation: impl Future<Output = io::Result<T>>,
) -> Result<T, WslError> {
    let action = WslAction::Spawn;
    tokio::time::timeout(after, operation)
        .await
        .map_err(|_| WslError::Timeout { action, after })?
        .map_err(|source| WslError::Spawn { action, source })
}

async fn read_release(io: &mut AgentIo) -> io::Result<Option<Release>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid WSL release preamble");
    let mut reader = BufReader::new(&mut io.from_agent);
    let mut line = String::new();
    (&mut reader).take(64).read_line(&mut line).await?;
    let len = line
        .strip_prefix("WISP-RELEASE ")
        .and_then(|s| s.strip_suffix('\n'))
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n <= MAX_RELEASE)
        .ok_or_else(invalid)?;
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await?;
    let mut trailer = [0; TRAILER.len()];
    reader.read_exact(&mut trailer).await?;
    if trailer != TRAILER || body.contains(&0) || !reader.buffer().is_empty() {
        return Err(invalid());
    }
    let text = std::str::from_utf8(&body).map_err(|_| invalid())?;
    Ok(Release::parse(text))
}

async fn resume(io: &mut AgentIo) -> io::Result<()> {
    io.to_agent.write_all(b"1\n").await?;
    io.to_agent.flush().await
}
