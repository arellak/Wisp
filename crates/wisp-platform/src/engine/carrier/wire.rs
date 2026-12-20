use std::{io, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter},
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use wisp_agent_proto::{CARRIER_MAGIC, Frame, FrameDecoder, MuxError};

use crate::{engine::AgentError, wsl::decode_output};

const OUTBOX: usize = 256;
const INBOX: usize = 256;
const WRITE_BUFFER: usize = 256 * 1024;
const READ_BUFFER: usize = 256 * 1024;
const FOREIGN_OUTPUT_LIMIT: usize = 4096;
const FOREIGN_OUTPUT_WAIT: Duration = Duration::from_millis(500);

pub(super) type Outbox = mpsc::Sender<Frame>;
pub(super) type Inbox = mpsc::Receiver<Result<Frame, AgentError>>;

/// Writes the magic, then drains the outbox, batching frames into few writes.
pub(super) fn spawn_writer<W>(writer: W) -> (Outbox, JoinHandle<()>)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Frame>(OUTBOX);
    let task = tokio::spawn(async move {
        let result: Result<(), AgentError> = async {
            let mut writer = BufWriter::with_capacity(WRITE_BUFFER, writer);
            writer.write_all(&CARRIER_MAGIC).await?;
            writer.flush().await?;
            let mut encoded = Vec::with_capacity(WRITE_BUFFER);
            while let Some(frame) = rx.recv().await {
                encoded.clear();
                encode(&frame, &mut encoded)?;
                while encoded.len() < WRITE_BUFFER
                    && let Ok(next) = rx.try_recv()
                {
                    encode(&next, &mut encoded)?;
                }
                writer.write_all(&encoded).await?;
                if rx.is_empty() {
                    writer.flush().await?;
                }
            }
            writer.flush().await?;
            writer.shutdown().await?;
            Ok(())
        }
        .await;
        if let Err(e) = result {
            tracing::debug!(error = %e, "the carrier writer stopped");
        }
    });
    (tx, task)
}

fn encode(frame: &Frame, out: &mut Vec<u8>) -> Result<(), AgentError> {
    frame
        .encode_into(out)
        .map_err(|e| AgentError::Protocol(e.to_string()))
}

/// Reads the agent's magic. `wsl.exe` prints its own errors on stdout, so anything else is
/// decoded and reported as the reason the engine did not start.
pub(super) async fn read_magic<R>(reader: &mut R) -> Result<(), AgentError>
where
    R: AsyncRead + Unpin,
{
    let mut magic = [0; CARRIER_MAGIC.len()];
    let mut filled = 0;
    while filled < magic.len() {
        let n = reader.read(&mut magic[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Err(AgentError::Closed);
            }
            break;
        }
        if magic[..filled + n] != CARRIER_MAGIC[..filled + n] {
            filled += n;
            return Err(foreign_output(reader, &magic[..filled]).await);
        }
        filled += n;
    }
    if filled < magic.len() {
        return Err(foreign_output(reader, &magic[..filled]).await);
    }
    Ok(())
}

async fn foreign_output<R: AsyncRead + Unpin>(reader: &mut R, start: &[u8]) -> AgentError {
    let mut bytes = start.to_vec();
    let mut chunk = [0; 1024];
    let until = Instant::now() + FOREIGN_OUTPUT_WAIT;
    while bytes.len() < FOREIGN_OUTPUT_LIMIT {
        match timeout_at(until, reader.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => bytes.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    let text = decode_output(&bytes);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        AgentError::Protocol(MuxError::BadMagic(bytes).to_string())
    } else {
        AgentError::Failed(text)
    }
}

/// Forwards decoded frames after the magic. The channel closes on EOF; a protocol or I/O
/// error is sent as the last item.
pub(super) fn spawn_reader<R>(mut reader: R) -> (Inbox, JoinHandle<()>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(INBOX);
    let task = tokio::spawn(async move {
        let result: Result<(), AgentError> = async {
            let mut decoder = FrameDecoder::new();
            let mut buf = vec![0; READ_BUFFER];
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                decoder.push(&buf[..n]);
                while let Some(frame) = decoder
                    .next_frame()
                    .map_err(|e| AgentError::Protocol(e.to_string()))?
                {
                    if tx.send(Ok(frame)).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
        .await;
        match result {
            Err(AgentError::Io(e)) if is_disconnect(&e) => {}
            Err(e) => {
                let _ = tx.send(Err(e)).await;
            }
            Ok(()) => {}
        }
    });
    (rx, task)
}

fn is_disconnect(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset,
    )
}

/// Waits until the writer has flushed everything queued before `outbox` was dropped.
pub(super) async fn close_writer(outbox: Outbox, mut writer: JoinHandle<()>, grace: Duration) {
    drop(outbox);
    if timeout(grace, &mut writer).await.is_err() {
        writer.abort();
        let _ = writer.await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;
    use wisp_agent_proto::StreamId;

    use super::*;

    #[tokio::test]
    async fn writer_and_reader_round_trip() {
        let (a, mut b) = duplex(1024);
        let (outbox, writer) = spawn_writer(a);
        for i in 0..50u64 {
            outbox.send(Frame::ping(i)).await.unwrap();
        }
        close_writer(outbox, writer, Duration::from_secs(5)).await;
        read_magic(&mut b).await.unwrap();
        let (mut inbox, _task) = spawn_reader(b);
        for i in 0..50u64 {
            let frame = inbox.recv().await.unwrap().unwrap();
            assert_eq!(frame.stream, StreamId::CONTROL);
            assert_eq!(frame.nonce().unwrap(), i);
        }
        assert!(inbox.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_stalled_writer_does_not_survive_the_close_deadline() {
        let (writer, _blocked_peer) = duplex(1);
        let (outbox, task) = spawn_writer(writer);
        let retained = outbox.clone();
        close_writer(outbox, task, Duration::ZERO).await;
        assert!(retained.is_closed());
    }

    #[tokio::test]
    async fn wsl_errors_on_stdout_are_decoded() {
        let (mut a, mut b) = duplex(4096);
        let message = "There is no distribution with the supplied name.\r\nError code: Wsl/Service/WSL_E_DISTRO_NOT_FOUND\r\n";
        let utf16: Vec<u8> = message.encode_utf16().flat_map(u16::to_le_bytes).collect();
        a.write_all(&utf16).await.unwrap();
        drop(a);
        match read_magic(&mut b).await {
            Err(AgentError::Failed(text)) => {
                assert!(text.contains("WSL_E_DISTRO_NOT_FOUND"), "{text}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn eof_before_the_magic_is_closed() {
        let (a, mut b) = duplex(64);
        drop(a);
        assert!(matches!(read_magic(&mut b).await, Err(AgentError::Closed)));
    }
}
