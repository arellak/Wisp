use std::{io, pin::Pin, process::Stdio};

use futures_util::{Stream, StreamExt, stream};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
};
use tracing::debug;
#[cfg(windows)]
use wisp_platform::wsl::{KillOnCloseJob, spawn_in_job};

use super::cli::CommandLine;
use crate::state::logs::LogSource;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CHUNK: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessEvent {
    Output(LogSource, Vec<u8>),
    /// The exit code, or why the process could not be waited for.
    Exited(Result<i32, String>),
}

/// Dropping the stream kills the process and, on Windows, its CLI plugin children.
pub type ProcessStream = Pin<Box<dyn Stream<Item = ProcessEvent>>>;

/// Starts command lines; [`TokioRunner`] spawns real processes, tests use a fake.
pub trait ProcessRunner {
    fn spawn(&self, line: &CommandLine) -> io::Result<ProcessStream>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TokioRunner;

fn reader<R: AsyncRead + Unpin + 'static>(
    source: LogSource,
    pipe: Option<R>,
) -> Pin<Box<dyn Stream<Item = ProcessEvent>>> {
    let Some(pipe) = pipe else {
        return Box::pin(stream::empty());
    };
    Box::pin(stream::unfold(Some(pipe), move |pipe| async move {
        let mut pipe = pipe?;
        let mut buffer = vec![0u8; CHUNK];
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => None,
            Ok(n) => {
                buffer.truncate(n);
                Some((ProcessEvent::Output(source, buffer), Some(pipe)))
            }
        }
    }))
}

/// Output of both pipes until they close, then the exit code; the child is killed when the
/// stream is dropped first.
fn events(mut child: Child, #[cfg(windows)] job: KillOnCloseJob) -> ProcessStream {
    let output = stream::select(
        reader(LogSource::Stdout, child.stdout.take()),
        reader(LogSource::Stderr, child.stderr.take()),
    );
    let exit = stream::once(async move {
        let status = child.wait().await;
        // Keep the job in the stream even while stdout/stderr are still draining.
        #[cfg(windows)]
        drop(job);
        ProcessEvent::Exited(match status {
            Ok(status) => Ok(status.code().unwrap_or(-1)),
            Err(error) => Err(error.to_string()),
        })
    });
    Box::pin(output.chain(exit))
}

impl ProcessRunner for TokioRunner {
    fn spawn(&self, line: &CommandLine) -> io::Result<ProcessStream> {
        debug!(program = %line.program.display(), "spawn {}", line.display());
        let mut command = Command::new(&line.program);
        command
            .args(&line.args)
            .env("DOCKER_HOST", &line.host)
            .env_remove("DOCKER_CONTEXT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // docker.exe compose starts a separate plugin. Assign the process
            // before it runs so cancelling a command cannot leave that child behind.
            let (child, job) = spawn_in_job(&mut command, CREATE_NO_WINDOW)?;
            Ok(events(child, job))
        }
        #[cfg(not(windows))]
        Ok(events(command.spawn()?))
    }
}
