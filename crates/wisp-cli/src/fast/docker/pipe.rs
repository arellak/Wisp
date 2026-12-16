//! Finite I/O over a hijacked Docker connection. Only non-TTY commands
//! accept stdin and carry separate stdout and stderr frames.

use std::io;

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, split};

use super::{LIMIT, Output, PIPE_LIMIT, process};

pub(super) enum Channels<'a> {
    Buffered(Option<&'a [u8]>),
    Tty,
    Stream(Box<super::stream::Transfer>),
}

impl Channels<'_> {
    pub fn stdin(&self) -> bool {
        match self {
            Self::Buffered(input) => input.is_some(),
            Self::Tty => false,
            Self::Stream(files) => files.stdin(),
        }
    }

    pub async fn exchange(
        self,
        stream: impl AsyncRead + AsyncWrite + Unpin,
        mut output: Output,
    ) -> Result<Output> {
        match self {
            Self::Buffered(input) => exchange(stream, output, input).await,
            Self::Tty => {
                // Docker merges both descriptors into one unframed terminal stream.
                let remaining = LIMIT.saturating_sub(output.stdout.len() + output.stderr.len());
                let read = stream
                    .take(remaining as u64 + 1)
                    .read_to_end(&mut output.stdout)
                    .await
                    .context("reading Docker TTY output failed, command outcome unknown")?;
                ensure!(read <= remaining, "Docker output exceeds 4 MiB");
                Ok(output)
            }
            Self::Stream(files) => files.exchange(stream, output).await,
        }
    }
}

async fn send(mut writer: impl AsyncWrite + Unpin, input: &[u8]) -> io::Result<()> {
    for chunk in input.chunks(256 * 1024) {
        writer.write_all(chunk).await?;
    }
    close_write(writer).await
}

pub(super) async fn close_write(mut writer: impl AsyncWrite + Unpin) -> io::Result<()> {
    // ADR-011: on a Windows message pipe, CloseWrite is one empty message.
    // Tokio's NamedPipeClient shutdown only flushes. A single write (unlike
    // write_all on an empty slice) reaches mio after the previous write.
    if writer.write(&[]).await? != 0 {
        return Err(io::Error::other("unexpected pipe close-write length"));
    }
    writer.shutdown().await
}

pub(super) async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    output: Output,
    input: Option<&[u8]>,
) -> Result<Output> {
    let Some(input) = input else {
        return process::read_output(stream, output).await;
    };
    let (reader, writer) = split(stream);
    let response = process::read_limited(reader, output, PIPE_LIMIT);
    tokio::pin!(response);
    // A command may produce more than the pipe capacity before reading
    // stdin, or exit without consuming all of it. Always drain its output.
    tokio::select! {
        biased;
        result = &mut response => result,
        sent = send(writer, input) => {
            if let Err(error) = sent
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(error).context("writing Docker stdin failed, command outcome unknown");
            }
            response.await
        }
    }
}
