//! The carrier between wispd and the agent: magic, then mux frames (docs/agent-protocol.md).

use std::{io, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter},
    sync::{Notify, mpsc},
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
pub struct Outbox {
    frames: mpsc::Sender<Frame>,
    finish: Arc<Notify>,
}

impl Outbox {
    pub async fn send(&self, frame: Frame) -> Result<(), CarrierError> {
        self.frames
            .send(frame)
            .await
            .map_err(|_| CarrierError::Closed)
    }

    pub async fn control(&self, message: &AgentMessage) -> Result<(), CarrierError> {
        self.send(Frame::control(message)?).await
    }

    /// A shutdown acknowledgement must not delay SIGTERM. Return the frame
    /// if it needs to be sent as part of the bounded final flush.
    pub fn try_control(&self, message: &AgentMessage) -> Result<Option<Frame>, CarrierError> {
        match self.frames.try_send(Frame::control(message)?) {
            Ok(()) => Ok(None),
            Err(mpsc::error::TrySendError::Full(frame)) => Ok(Some(frame)),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(CarrierError::Closed),
        }
    }
}

/// Writes the magic, then drains the outbox, batching frames into few writes.
pub fn spawn_writer<W>(writer: W) -> (Outbox, JoinHandle<Result<(), CarrierError>>)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Frame>(OUTBOX);
    let finish = Arc::new(Notify::new());
    let outbox = Outbox {
        frames: tx,
        finish: Arc::clone(&finish),
    };
    let task = tokio::spawn(async move {
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER, writer);
        writer.write_all(&CARRIER_MAGIC).await?;
        writer.flush().await?;
        let mut encoded = Vec::with_capacity(WRITE_BUFFER);
        let mut closing = false;
        loop {
            let frame = tokio::select! {
                biased;
                () = finish.notified(), if !closing => {
                    // A client or filesystem worker can outlive Exiting. Fence those
                    // producers here, while preserving every frame already queued.
                    rx.close();
                    closing = true;
                    continue;
                }
                frame = rx.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            };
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
    (outbox, task)
}

/// Stop accepting frames, drain the queue, and reap the writer even on timeout.
pub async fn close(
    outbox: Outbox,
    writer: JoinHandle<Result<(), CarrierError>>,
    grace: Duration,
) -> Result<(), CarrierError> {
    close_after(outbox, writer, grace, std::future::ready(())).await
}

/// Final log lines and Exiting share the flush deadline. A full outbound
/// queue must not block indefinitely before we even begin closing it.
pub async fn close_after(
    outbox: Outbox,
    mut writer: JoinHandle<Result<(), CarrierError>>,
    grace: Duration,
    finalize: impl Future<Output = ()>,
) -> Result<(), CarrierError> {
    let deadline = tokio::time::Instant::now() + grace;
    let finished = tokio::time::timeout_at(deadline, finalize).await.is_ok();
    outbox.finish.notify_one();
    drop(outbox);
    match tokio::time::timeout_at(deadline, &mut writer).await {
        Ok(_) if !finished => Err(CarrierError::Io(io::ErrorKind::TimedOut.into())),
        Ok(Ok(result)) => result,
        Ok(Err(join)) => Err(CarrierError::Io(io::Error::other(join))),
        Err(_) => {
            writer.abort();
            let _ = writer.await;
            Err(CarrierError::Io(io::ErrorKind::TimedOut.into()))
        }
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

    #[tokio::test(start_paused = true)]
    async fn close_drains_queued_frames_without_waiting_for_other_outbox_clones() {
        let (a, b) = duplex(1024);
        let (outbox, writer) = spawn_writer(a);
        let other = outbox.clone();
        let mut inbox = spawn_reader(b);
        outbox.send(Frame::ping(7)).await.unwrap();
        let start = tokio::time::Instant::now();
        close(outbox, writer, Duration::from_secs(5)).await.unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert!(matches!(
            other.send(Frame::ping(8)).await,
            Err(CarrierError::Closed),
        ));
        assert_eq!(inbox.recv().await.unwrap().unwrap().nonce().unwrap(), 7);
        assert!(inbox.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_acknowledgement_can_be_deferred_without_reordering_messages() {
        let (a, b) = duplex(1);
        let (outbox, writer) = spawn_writer(a);
        for i in 0..OUTBOX {
            outbox.send(Frame::ping(i as u64)).await.unwrap();
        }
        let ack = AgentMessage::Response {
            id: 12,
            outcome: wisp_agent_proto::Outcome::Result(wisp_agent_proto::Reply::Ok),
        };
        let pending = outbox.try_control(&ack).unwrap().unwrap();
        let mut inbox = spawn_reader(b);
        let sender = outbox.clone();
        let closing = tokio::spawn(close_after(
            outbox,
            writer,
            Duration::from_secs(5),
            async move {
                sender.send(pending).await.unwrap();
            },
        ));
        for i in 0..OUTBOX {
            assert_eq!(
                inbox.recv().await.unwrap().unwrap().nonce().unwrap(),
                i as u64,
            );
        }
        assert_eq!(
            inbox
                .recv()
                .await
                .unwrap()
                .unwrap()
                .decode_control::<AgentMessage>()
                .unwrap(),
            ack,
        );
        closing.await.unwrap().unwrap();
        assert!(inbox.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_cannot_block_the_last_shutdown_message_forever() {
        let (a, _peer) = duplex(1);
        let (outbox, writer) = spawn_writer(a);
        for i in 0..OUTBOX {
            outbox.send(Frame::ping(i as u64)).await.unwrap();
        }
        let other = outbox.clone();
        let grace = Duration::from_secs(5);
        let start = tokio::time::Instant::now();
        let result = close_after(outbox, writer, grace, async {
            let _ = other.send(Frame::ping(999)).await;
        })
        .await;
        assert!(matches!(result, Err(CarrierError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        assert_eq!(start.elapsed(), grace);
        assert!(matches!(
            other.send(Frame::ping(7)).await,
            Err(CarrierError::Closed),
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_guest_writer_is_reaped_on_timeout() {
        let (a, _peer) = duplex(1);
        let (outbox, writer) = spawn_writer(a);
        let other = outbox.clone();
        assert!(matches!(
            close(outbox, writer, Duration::from_secs(1)).await,
            Err(CarrierError::Io(e)) if e.kind() == io::ErrorKind::TimedOut,
        ));
        assert!(matches!(
            other.send(Frame::ping(1)).await,
            Err(CarrierError::Closed),
        ));
    }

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
