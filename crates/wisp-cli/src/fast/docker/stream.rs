//! Explicit bulk transfers. Raw bytes stay out of JSON and PowerShell.
//! The Docker attach stream, wait registration and exit handling are shared
//! with the small buffered path.

use std::{io, path::Path};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    fs::File,
    io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
        split,
    },
};

use super::{Channels, Engine, LIMIT, Output, command::Pipe, pipe, process};

#[cfg(test)]
mod tests;

const MAX_BYTES: u64 = 1024 * 1024 * 1024;
const CHUNK: usize = 256 * 1024;

#[derive(Default)]
struct Plan<'a> {
    input: Option<&'a Path>,
    output: Option<&'a Path>,
}

fn parse(args: &[String]) -> Result<(Plan<'_>, Pipe)> {
    let mut plan = Plan::default();
    let mut count = false;
    let mut args = args.iter();
    loop {
        match args.next().map(String::as_str) {
            Some("--") => break,
            Some("--input") if plan.input.is_none() => {
                let path = Path::new(args.next().context("missing input file")?);
                ensure!(path.is_absolute(), "use an absolute input path");
                plan.input = Some(path);
            }
            Some("--output") if plan.output.is_none() && !count => {
                let path = Path::new(args.next().context("missing output file")?);
                ensure!(path.is_absolute(), "use an absolute output path");
                plan.output = Some(path);
            }
            Some("--count") if !count && plan.output.is_none() => count = true,
            _ => bail!("expected stream [--input FILE] --output FILE|--count -- COMMAND"),
        }
    }
    ensure!(count || plan.output.is_some(), "supply --output or --count");
    let command = Pipe::transfer(args.as_slice(), plan.input.is_some())
        .context("use local exec or run --rm without a TTY, with -i only for --input")?;
    Ok((plan, command))
}

pub(super) async fn execute(engine: &Engine, args: &[String]) -> Result<Output> {
    let (plan, command) = parse(args)?;
    let channels = Channels::Stream(Box::new(Transfer::open(plan).await?));
    match command {
        Pipe::Exec { name, argv } => process::exec(engine, &name, argv, channels).await,
        Pipe::Run(options) => process::create(engine, options, channels).await,
    }
}

pub(super) struct Transfer {
    input: Option<(File, u64)>,
    output: Option<BufWriter<File>>,
}

impl Transfer {
    async fn open(plan: Plan<'_>) -> Result<Self> {
        let input = match plan.input {
            Some(path) => {
                ensure!(
                    tokio::fs::symlink_metadata(path).await?.is_file(),
                    "use a regular input file",
                );
                let file = File::open(path).await.context("cannot open stream input")?;
                let metadata = file.metadata().await?;
                ensure!(
                    metadata.is_file() && metadata.len() <= MAX_BYTES,
                    "expected an input file of at most 1 GiB",
                );
                Some((file, metadata.len()))
            }
            None => None,
        };
        let output = match plan.output {
            Some(path) => {
                // Refuse to truncate a file even if its name was absent
                // when the request was formed in the parent shell.
                let file = File::options()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .await
                    .context("stream output requires a new file")?;
                ensure!(
                    file.metadata().await?.is_file(),
                    "use a regular output file",
                );
                Some(BufWriter::with_capacity(CHUNK, file))
            }
            None => None,
        };
        Ok(Self { input, output })
    }

    pub(super) fn stdin(&self) -> bool {
        self.input.is_some()
    }

    pub(super) async fn exchange(
        self,
        stream: impl AsyncRead + AsyncWrite + Unpin,
        mut result: Output,
    ) -> Result<Output> {
        let mut sent = 0;
        let received = if let Some((file, len)) = self.input {
            let (reader, writer) = split(stream);
            let response = receive(reader, self.output, &mut result.stderr);
            tokio::pin!(response);
            tokio::select! {
                biased;
                bytes = &mut response => bytes?,
                done = upload(file, len, writer, &mut sent) => {
                    if let Err(e) = done && e.kind() != io::ErrorKind::BrokenPipe {
                        return Err(e).context("stream upload failed, command outcome unknown");
                    }
                    response.await?
                }
            }
        } else {
            receive(stream, self.output, &mut result.stderr).await?
        };
        result.stdout = serde_json::to_vec(&serde_json::json!({
            "stdin": sent,
            "stdout": received,
            "stderr": result.stderr.len(),
        }))?;
        result.stdout.push(b'\n');
        Ok(result)
    }
}

async fn upload(
    mut file: File,
    len: u64,
    mut writer: impl AsyncWrite + Unpin,
    sent: &mut u64,
) -> io::Result<()> {
    // Limit this request to the original length even if another process
    // appends to the file while the command is running.
    let mut buf = vec![0; CHUNK];
    while *sent < len {
        let n = (len - *sent).min(CHUNK as u64) as usize;
        file.read_exact(&mut buf[..n]).await?;
        let mut chunk = &buf[..n];
        while !chunk.is_empty() {
            let n = writer.write(chunk).await?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            *sent += n as u64;
            chunk = &chunk[n..];
        }
    }
    pipe::close_write(writer).await
}

async fn receive(
    reader: impl AsyncRead + Unpin,
    mut file: Option<BufWriter<File>>,
    errors: &mut Vec<u8>,
) -> Result<u64> {
    let mut reader = BufReader::with_capacity(CHUNK, reader);
    let mut count = 0u64;
    while let Some((channel, mut length)) = process::next_frame(&mut reader).await? {
        if channel == 2 {
            ensure!(
                length <= LIMIT.saturating_sub(errors.len()),
                "stream stderr exceeds 4 MiB",
            );
            process::append_frame(&mut reader, errors, length).await?;
            continue;
        }
        ensure!(
            length as u64 <= MAX_BYTES - count,
            "stream stdout exceeds 1 GiB",
        );
        while length > 0 {
            // Count only bytes received. Keep any multiplexed header already
            // in this buffer for next_frame, even in discard mode.
            let buf = reader.fill_buf().await?;
            ensure!(!buf.is_empty(), "truncated Docker stdout frame");
            let n = length.min(buf.len());
            if let Some(file) = &mut file {
                file.write_all(&buf[..n]).await?;
            }
            reader.consume(n);
            length -= n;
            count += n as u64;
        }
    }
    if let Some(mut file) = file {
        file.flush().await?;
    }
    Ok(count)
}
