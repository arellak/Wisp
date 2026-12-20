use std::io;

use anyhow::{Context, Result, bail, ensure};
use hyper::Method;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, BufReader},
    time::{Duration, Instant, sleep},
};

use super::{LIMIT, Output, api::Engine, command::Create, display, pipe::Channels};

pub(super) fn object_id(response: &Value) -> Result<&str> {
    response["Id"]
        .as_str()
        .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("Docker did not return a full object ID")
}

fn exit_code(value: &Value) -> Result<i32> {
    value
        .as_u64()
        .and_then(|code| i32::try_from(code).ok())
        .context("Docker did not return a valid exit code")
}

/// A hijacked, non-TTY connection uses an 8-byte big-endian frame header.
/// EOF is valid only between frames. Never allocate the peer's declared size
/// until it fits the combined stdout and stderr budget.
pub(super) async fn next_frame(
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<Option<(u8, usize)>> {
    let mut header = [0; 8];
    let read = stream.read(&mut header).await?;
    if read == 0 {
        return Ok(None);
    }
    if read < header.len() {
        stream.read_exact(&mut header[read..]).await?;
    }
    ensure!(header[1..4] == [0; 3], "invalid Docker stream header");
    let length = u32::from_be_bytes(header[4..].try_into()?) as usize;
    match header[0] {
        channel @ (1 | 2) => Ok(Some((channel, length))),
        3 => {
            let mut message = vec![0; length.min(4096)];
            stream.read_exact(&mut message).await?;
            bail!(
                "Docker stream failed: {}",
                String::from_utf8_lossy(&message),
            );
        }
        other => bail!("invalid Docker output channel {other}"),
    }
}

/// Append an already budgeted payload directly to the destination's spare
/// capacity. Never read the start of the next multiplexed frame into it.
pub(super) async fn append_frame(
    stream: &mut (impl AsyncRead + Unpin),
    channel: &mut Vec<u8>,
    length: usize,
) -> io::Result<()> {
    channel.reserve(length);
    let mut payload = stream.take(length as u64);
    while payload.limit() > 0 {
        if payload.read_buf(channel).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(())
}

pub(super) async fn read_output(stream: impl AsyncRead + Unpin, output: Output) -> Result<Output> {
    read_limited(stream, output, LIMIT).await
}

pub(super) async fn read_limited(
    stream: impl AsyncRead + Unpin,
    mut output: Output,
    limit: usize,
) -> Result<Output> {
    // Read adjacent headers and short payloads in one trip to the pipe.
    let mut stream = BufReader::with_capacity(64 * 1024, stream);
    while let Some((kind, length)) = next_frame(&mut stream).await? {
        let used = output.stdout.len() + output.stderr.len();
        ensure!(
            length <= limit.saturating_sub(used),
            "Docker output exceeds {} MiB",
            limit >> 20,
        );
        let channel = if kind == 1 {
            &mut output.stdout
        } else {
            &mut output.stderr
        };
        append_frame(&mut stream, channel, length).await?;
    }
    Ok(output)
}

pub(super) async fn exec(
    engine: &Engine,
    name: &str,
    argv: Vec<String>,
    channels: Channels<'_>,
) -> Result<Output> {
    let tty = matches!(channels, Channels::Tty);
    let created = engine
        .create(
            &format!("/containers/{name}/exec"),
            &json!({
                "AttachStdout":true,
                "AttachStderr":true,
                "AttachStdin":channels.stdin(),
                "Tty":tty,
                "Cmd":argv,
            }),
        )
        .await?;
    let id = object_id(&created)?;
    let stream = engine
        .upgrade(
            &format!("/exec/{id}/start"),
            Some(&json!({"Detach":false,"Tty":tty})),
        )
        .await?;
    let mut output = channels.exchange(stream, Output::default()).await?;
    // EOF can race the daemon's exit notification, or the command can close
    // both fds early. Only a terminal inspect response establishes success.
    let inspect = format!("/exec/{id}/json");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut pause = Duration::from_millis(1);
    loop {
        let state = engine
            .get(&inspect)
            .await?
            .context("Docker lost the exec")?;
        let running = state["Running"]
            .as_bool()
            .context("missing Docker exec state")?;
        if !running && !state["ExitCode"].is_null() {
            output.code = exit_code(&state["ExitCode"])?;
            return Ok(output);
        }
        ensure!(
            Instant::now() < deadline,
            "Docker exec {id} has no final status after output closed",
        );
        sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(64));
    }
}

pub(super) async fn create(
    engine: &Engine,
    options: Create,
    channels: Channels<'_>,
) -> Result<Output> {
    let created = engine.create(&options.path, &options.body).await?;
    let id = object_id(&created)?;
    let mut output = Output::default();
    if !options.run || options.detached {
        display::warnings(&created, &mut output)?;
        if options.detached {
            engine
                .change(Method::POST, &format!("/containers/{id}/start"))
                .await
                .with_context(|| format!("could not confirm start of container {id}"))?;
        }
        output.stdout = format!("{id}\n").into_bytes();
        ensure!(
            output.stdout.len() + output.stderr.len() <= LIMIT,
            "Docker output exceeds 4 MiB",
        );
        return Ok(output);
    }

    // An immediate exit can remove the container before a later wait reaches
    // Moby. Wait for the attach upgrade and wait response headers first.
    let subscriptions = async {
        display::warnings(&created, &mut output)?;
        let stdin = if channels.stdin() { "&stdin=1" } else { "" };
        let attach = format!("/containers/{id}/attach?stream=1{stdin}&stdout=1&stderr=1");
        let start = format!("/containers/{id}/start");
        // Each operation takes its own connection. Prepare the start socket
        // concurrently but keep the mutation behind both subscriptions.
        tokio::try_join!(
            biased;
            engine.upgrade(&attach, None),
            engine.wait_removed(id),
            engine.prepare_change(Method::POST, &start),
        )
    }
    .await;
    let (stream, wait, start) = match subscriptions {
        Ok(subscriptions) => subscriptions,
        Err(error) => {
            let cleanup = format!("/containers/{id}?v=1");
            if let Err(cleanup) = engine.change(Method::DELETE, &cleanup).await {
                return Err(error).context(format!("could not clean up container {id}: {cleanup}"));
            }
            return Err(error);
        }
    };

    // From here on start may have succeeded even if its response is lost.
    // Moby owns AutoRemove. Never replay start or force-remove a live task.
    let (_, mut output, result) = tokio::try_join!(
        start.submit(),
        channels.exchange(stream, output),
        wait.result(),
    )
    .with_context(|| format!("Docker run failed for container {id}"))?;
    if !result["Error"].is_null() {
        bail!(
            "Docker wait failed: {}",
            result["Error"]["Message"]
                .as_str()
                .unwrap_or("unknown error"),
        );
    }
    output.code = exit_code(&result["StatusCode"])?;
    Ok(output)
}
