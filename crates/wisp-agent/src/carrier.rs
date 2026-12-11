//! The carrier between wispd and the agent: magic, then mux frames (docs/agent-protocol.md).

use std::{io, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter},
    sync::mpsc,
    task::JoinHandle,
};
use wisp_agent_proto::{AgentMessage, CARRIER_MAGIC, Frame, FrameDecoder, MuxError, check_magic};

const OUTBOX: usize = 256;
const WRITE_BUFFER: usize = 256 * 1024;
const READ_BUFFER: usize = 64 * 1024;
const INBOX: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum CarrierError {
    #[error(transparent)]
    Mux(#[from] MuxError),
    #[error("carrier I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("the carrier is closed")]
    Closed,
}

/// Queue of frames for the writer task. Cloned into every stream task.
#[derive(Debug, Clone)]
pub struct Outbox(mpsc::Sender<Frame>);

impl Outbox {
    pub async fn send(&self, frame: Frame) -> Result<(), CarrierError> {
        self.0.send(frame).await.map_err(|_| CarrierError::Closed)
    }

    pub async fn control(&self, message: &AgentMessage) -> Result<(), CarrierError> {
        self.send(Frame::control(message)?).await
    }
}

/// Writes the magic, then drains the outbox, batching frames into few writes.
pub fn spawn_writer<W>(writer: W) -> (Outbox, JoinHandle<Result<(), CarrierError>>)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Frame>(OUTBOX);
    let task = tokio::spawn(async move {
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER, writer);
        writer.write_all(&CARRIER_MAGIC).await?;
        writer.flush().await?;
        let mut encoded = Vec::with_capacity(WRITE_BUFFER);
        while let Some(frame) = rx.recv().await {
            encoded.clear();
            frame.encode_into(&mut encoded)?;
            while encoded.len() < WRITE_BUFFER
                && let Ok(next) = rx.try_recv()
            {
                next.encode_into(&mut encoded)?;
            }
            writer.write_all(&encoded).await?;
            if rx.is_empty() {
                writer.flush().await?;
            }
        }
        writer.flush().await?;
        Ok(())
    });
    (Outbox(tx), task)
}

/// Waits until the writer has flushed everything queued before `outbox` was dropped.
pub async fn close(
    outbox: Outbox,
    writer: JoinHandle<Result<(), CarrierError>>,
    grace: Duration,
) -> Result<(), CarrierError> {
    drop(outbox);
    match tokio::time::timeout(grace, writer).await {
        Ok(Ok(result)) => result,
        Ok(Err(join)) => Err(CarrierError::Io(io::Error::other(join))),
        Err(_) => Err(CarrierError::Io(io::ErrorKind::TimedOut.into())),
    }
}

/// Checks the host's magic, then forwards decoded frames. The channel closes on EOF; a
/// protocol or I/O error is sent as the last item.
pub fn spawn_reader<R>(mut reader: R) -> mpsc::Receiver<Result<Frame, CarrierError>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(INBOX);
    tokio::spawn(async move {
        let result = async {
            let mut magic = [0; CARRIER_MAGIC.len()];
            reader.read_exact(&mut magic).await?;
            check_magic(&magic)?;
            let mut decoder = FrameDecoder::new();
            let mut buf = vec![0; READ_BUFFER];
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                decoder.push(&buf[..n]);
                while let Some(frame) = decoder.next_frame()? {
                    if tx.send(Ok(frame)).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
        .await;
        if let Err(e) = result {
            let e = match e {
                CarrierError::Io(io) if io.kind() == io::ErrorKind::UnexpectedEof => return,
                other => other,
            };
            let _ = tx.send(Err(e)).await;
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;
    use wisp_agent_proto::{AgentHello, PROTOCOL_VERSION, StreamId};

    use super::*;

    #[tokio::test]
    async fn writer_and_reader_round_trip() {
        let (a, b) = duplex(1024);
        let (outbox, writer) = spawn_writer(a);
        let mut inbox = spawn_reader(b);
        let hello = AgentMessage::Hello(AgentHello {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "test".to_owned(),
            boot_id: None,
            mem_total: None,
            network: None,
        });
        outbox.control(&hello).await.unwrap();
        for i in 0..100u64 {
            outbox.send(Frame::ping(i)).await.unwrap();
        }
        close(outbox, writer, Duration::from_secs(5)).await.unwrap();

        let first = inbox.recv().await.unwrap().unwrap();
        assert_eq!(first.decode_control::<AgentMessage>().unwrap(), hello);
        for i in 0..100u64 {
            let frame = inbox.recv().await.unwrap().unwrap();
            assert_eq!(frame.stream, StreamId::CONTROL);
            assert_eq!(frame.nonce().unwrap(), i);
        }
        assert!(inbox.recv().await.is_none());
    }

    #[tokio::test]
    async fn reader_rejects_a_foreign_carrier() {
        let (mut a, b) = duplex(1024);
        let mut inbox = spawn_reader(b);
        a.write_all(b"T\0h\0e\0r\0e\0 \0i\0s\0").await.unwrap();
        assert!(matches!(
            inbox.recv().await,
            Some(Err(CarrierError::Mux(MuxError::BadMagic(_)))),
        ));
    }
}
