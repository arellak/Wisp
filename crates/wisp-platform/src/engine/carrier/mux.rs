use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::{Semaphore, mpsc},
};
use tracing::debug;
use wisp_agent_proto::{
    Frame, FrameKind, INITIAL_WINDOW, MAX_DATA_LEN, MuxError, ResetCode, StreamId, Target,
};

use super::wire::Outbox;
use crate::engine::{ConnectFuture, Transport, TransportError, TransportKind};

const PIPE_BUFFER: usize = 256 * 1024;

enum Inbound {
    Data(Vec<u8>),
    Fin,
    Reset(StreamReset),
}

/// Why a mux stream ended early; the source of the `ConnectionReset` its reader sees.
#[derive(Debug, thiserror::Error)]
enum StreamReset {
    #[error("wisp-agent reset the stream ({code}): {reason}")]
    Agent { code: ResetCode, reason: String },
    #[error("wisp-agent sent an invalid RST: {0}")]
    Invalid(#[source] MuxError),
    #[error("the carrier closed")]
    CarrierClosed,
}

impl StreamReset {
    fn from_frame(frame: &Frame) -> Self {
        match frame.reset() {
            Ok((code, reason)) => Self::Agent { code, reason },
            Err(e) => Self::Invalid(e),
        }
    }
}

struct Slot {
    inbound: mpsc::UnboundedSender<Inbound>,
    credit: Arc<Semaphore>,
}

/// Docker connections as streams over the agent's stdio carrier (the ADR-011 fallback).
pub(super) struct Mux {
    outbox: Outbox,
    streams: Mutex<HashMap<StreamId, Slot>>,
    next_id: AtomicU32,
    closed: AtomicBool,
}

impl Mux {
    pub(super) fn new(outbox: Outbox) -> Arc<Self> {
        Arc::new(Self {
            outbox,
            streams: Mutex::new(HashMap::new()),
            next_id: AtomicU32::new(1),
            closed: AtomicBool::new(false),
        })
    }

    fn streams(&self) -> MutexGuard<'_, HashMap<StreamId, Slot>> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn open_streams(&self) -> usize {
        self.streams().len()
    }

    /// Routes a frame of a Docker stream. Returns a frame to answer with, if any.
    pub(super) fn deliver(&self, frame: Frame) -> Option<Frame> {
        let id = frame.stream;
        let mut streams = self.streams();
        match frame.kind {
            FrameKind::Data => {
                let delivered = frame.payload.len() <= MAX_DATA_LEN
                    && streams
                        .get(&id)
                        .is_some_and(|s| s.inbound.send(Inbound::Data(frame.payload)).is_ok());
                (!delivered).then(|| Frame::rst(id, ResetCode::UnknownStream, "no such stream"))
            }
            FrameKind::Fin => {
                if let Some(slot) = streams.get(&id) {
                    let _ = slot.inbound.send(Inbound::Fin);
                }
                None
            }
            FrameKind::Rst => {
                if let Some(slot) = streams.remove(&id) {
                    slot.credit.close();
                    let _ = slot
                        .inbound
                        .send(Inbound::Reset(StreamReset::from_frame(&frame)));
                }
                None
            }
            FrameKind::Window => {
                if let (Some(slot), Ok(increment)) = (streams.get(&id), frame.window_increment()) {
                    slot.credit.add_permits(increment as usize);
                }
                None
            }
            FrameKind::Open => Some(Frame::rst(
                id,
                ResetCode::Protocol,
                "the host opens streams",
            )),
            FrameKind::Ping | FrameKind::Pong => None,
        }
    }

    /// The carrier is gone: every stream ends and new connections fail.
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for (_, slot) in self.streams().drain() {
            slot.credit.close();
            let _ = slot
                .inbound
                .send(Inbound::Reset(StreamReset::CarrierClosed));
        }
    }

    fn allocate(
        &self,
    ) -> Result<(StreamId, mpsc::UnboundedReceiver<Inbound>, Arc<Semaphore>), TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let id = StreamId(self.next_id.fetch_add(2, Ordering::Relaxed));
        if id.0 == 0 || id.0 > u32::MAX - 2 {
            return Err(TransportError::Connect(io::Error::other(
                "the carrier ran out of stream ids",
            )));
        }
        let (inbound, inbound_rx) = mpsc::unbounded_channel();
        let credit = Arc::new(Semaphore::new(INITIAL_WINDOW as usize));
        self.streams().insert(
            id,
            Slot {
                inbound,
                credit: credit.clone(),
            },
        );
        Ok((id, inbound_rx, credit))
    }

    fn remove(&self, id: StreamId) {
        self.streams().remove(&id);
    }
}

pub struct StdioMuxTransport {
    mux: Arc<Mux>,
}

impl StdioMuxTransport {
    pub(super) fn new(mux: Arc<Mux>) -> Self {
        Self { mux }
    }
}

impl Transport for StdioMuxTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::StdioMux
    }

    fn connect(&self) -> ConnectFuture<'_> {
        Box::pin(async move {
            let (id, inbound, credit) = self.mux.allocate()?;
            if self
                .mux
                .outbox
                .send(Frame::open(id, Target::Docker))
                .await
                .is_err()
            {
                self.mux.remove(id);
                return Err(TransportError::Closed);
            }
            let (near, far) = tokio::io::duplex(PIPE_BUFFER);
            tokio::spawn(pump(self.mux.clone(), id, far, inbound, credit));
            Ok(Box::new(near) as crate::engine::EngineStream)
        })
    }
}

async fn pump(
    mux: Arc<Mux>,
    id: StreamId,
    far: DuplexStream,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    credit: Arc<Semaphore>,
) {
    let outbox = mux.outbox.clone();
    let (mut read, mut write) = tokio::io::split(far);
    let to_agent = async {
        let mut buf = vec![0; MAX_DATA_LEN];
        loop {
            let n = read.read(&mut buf).await?;
            if n == 0 {
                send(&outbox, Frame::fin(id)).await?;
                return io::Result::Ok(());
            }
            let permits = u32::try_from(n).unwrap_or(u32::MAX);
            credit
                .acquire_many(permits)
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::ConnectionReset))?
                .forget();
            send(&outbox, Frame::data(id, buf[..n].to_vec())).await?;
        }
    };
    let from_agent = async {
        while let Some(message) = inbound.recv().await {
            match message {
                Inbound::Data(bytes) => {
                    write.write_all(&bytes).await?;
                    let window = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                    send(&outbox, Frame::window(id, window)).await?;
                }
                Inbound::Fin => {
                    write.shutdown().await?;
                    return io::Result::Ok(());
                }
                Inbound::Reset(reason) => {
                    return Err(io::Error::new(io::ErrorKind::ConnectionReset, reason));
                }
            }
        }
        Err(io::ErrorKind::ConnectionReset.into())
    };
    if let Err(e) = tokio::try_join!(to_agent, from_agent) {
        debug!(stream = %id, error = %e, "mux stream aborted");
        if e.kind() != io::ErrorKind::ConnectionReset {
            let _ = outbox
                .send(Frame::rst(id, ResetCode::Aborted, &e.to_string()))
                .await;
        }
    }
    mux.remove(id);
}

async fn send(outbox: &Outbox, frame: Frame) -> io::Result<()> {
    outbox
        .send(frame)
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    async fn next(rx: &mut mpsc::Receiver<Frame>) -> Frame {
        timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn opens_pipelines_data_and_half_closes() {
        let (outbox, mut wire) = mpsc::channel(64);
        let mux = Mux::new(outbox);
        let transport = StdioMuxTransport::new(mux.clone());
        let mut stream = transport.connect().await.unwrap();
        let open = next(&mut wire).await;
        assert_eq!(open.kind, FrameKind::Open);
        assert_eq!(open.target().unwrap(), Some(Target::Docker));
        let id = open.stream;
        assert_eq!(id, StreamId(1));

        stream
            .write_all(b"GET /_ping HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        let data = next(&mut wire).await;
        assert_eq!(data.kind, FrameKind::Data);
        assert_eq!(data.payload, b"GET /_ping HTTP/1.1\r\n\r\n");
        assert_eq!(next(&mut wire).await.kind, FrameKind::Fin);

        assert!(
            mux.deliver(Frame::data(id, b"HTTP/1.1 200 OK\r\n\r\nOK".to_vec()))
                .is_none(),
        );
        assert!(mux.deliver(Frame::fin(id)).is_none());
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert_eq!(response, b"HTTP/1.1 200 OK\r\n\r\nOK");
        let window = next(&mut wire).await;
        assert_eq!(window.window_increment().unwrap(), 21);

        timeout(Duration::from_secs(5), async {
            while mux.open_streams() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let second = transport.connect().await.unwrap();
        assert_eq!(next(&mut wire).await.stream, StreamId(3));
        drop(second);
    }

    #[tokio::test]
    async fn sending_waits_for_credit() {
        let (outbox, mut wire) = mpsc::channel(1024);
        let mux = Mux::new(outbox);
        let transport = StdioMuxTransport::new(mux.clone());
        let mut stream = transport.connect().await.unwrap();
        let id = next(&mut wire).await.stream;
        let payload = vec![7u8; INITIAL_WINDOW as usize + 1000];
        let writer = tokio::spawn(async move {
            stream.write_all(&payload).await.unwrap();
            stream
        });
        let mut sent = 0;
        while sent < INITIAL_WINDOW as usize {
            sent += next(&mut wire).await.payload.len();
        }
        assert_eq!(sent, INITIAL_WINDOW as usize);
        assert!(
            timeout(Duration::from_millis(100), wire.recv())
                .await
                .is_err(),
            "no data beyond the window",
        );
        mux.deliver(Frame::window(id, 1000));
        assert_eq!(next(&mut wire).await.payload.len(), 1000);
        drop(writer.await.unwrap());
    }

    #[test]
    fn resets_keep_the_typed_code() {
        let (outbox, _wire) = mpsc::channel(64);
        let mux = Mux::new(outbox);
        let (id, mut inbound, _) = mux.allocate().unwrap();
        mux.deliver(Frame::rst(id, ResetCode::ConnectFailed, "no docker.sock"));
        match inbound.try_recv() {
            Ok(Inbound::Reset(StreamReset::Agent { code, reason })) => {
                assert_eq!(code, ResetCode::ConnectFailed);
                assert_eq!(reason, "no docker.sock");
            }
            _ => panic!("expected a typed reset"),
        }

        let (_, mut inbound, _) = mux.allocate().unwrap();
        mux.close();
        assert!(matches!(
            inbound.try_recv(),
            Ok(Inbound::Reset(StreamReset::CarrierClosed)),
        ));

        let error = io::Error::new(
            io::ErrorKind::ConnectionReset,
            StreamReset::Agent {
                code: ResetCode::UnknownTarget,
                reason: String::new(),
            },
        );
        assert!(matches!(
            error
                .get_ref()
                .and_then(|e| e.downcast_ref::<StreamReset>()),
            Some(StreamReset::Agent {
                code: ResetCode::UnknownTarget,
                ..
            }),
        ));
    }

    #[tokio::test]
    async fn reset_and_carrier_close_end_streams() {
        let (outbox, mut wire) = mpsc::channel(64);
        let mux = Mux::new(outbox);
        let transport = StdioMuxTransport::new(mux.clone());
        let mut stream = transport.connect().await.unwrap();
        let id = next(&mut wire).await.stream;
        mux.deliver(Frame::rst(id, ResetCode::ConnectFailed, "no docker.sock"));
        let mut buf = Vec::new();
        assert_eq!(stream.read_to_end(&mut buf).await.unwrap(), 0);

        assert_eq!(
            mux.deliver(Frame::data(StreamId(99), b"x".to_vec()))
                .unwrap()
                .reset()
                .unwrap()
                .0,
            ResetCode::UnknownStream,
        );

        let mut other = transport.connect().await.unwrap();
        next(&mut wire).await;
        mux.close();
        assert_eq!(other.read_to_end(&mut buf).await.unwrap(), 0);
        assert!(matches!(
            transport.connect().await,
            Err(TransportError::Closed),
        ));
    }
}
