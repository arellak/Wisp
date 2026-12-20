use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf},
    sync::{Notify, Semaphore, mpsc, oneshot},
    time::timeout,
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
    reset: oneshot::Sender<StreamReset>,
    credit: Arc<Semaphore>,
}

struct Channels {
    inbound: mpsc::UnboundedReceiver<Inbound>,
    reset: oneshot::Receiver<StreamReset>,
    credit: Arc<Semaphore>,
}

/// Docker connections as streams over the agent's stdio carrier (the ADR-011 fallback).
pub(super) struct Mux {
    outbox: Outbox,
    streams: Mutex<HashMap<StreamId, Slot>>,
    next_id: AtomicU32,
    closed: AtomicBool,
    closing: Notify,
}

impl Mux {
    pub(super) fn new(outbox: Outbox) -> Arc<Self> {
        Arc::new(Self {
            outbox,
            streams: Mutex::new(HashMap::new()),
            next_id: AtomicU32::new(1),
            closed: AtomicBool::new(false),
            closing: Notify::new(),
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
                    let _ = slot.reset.send(StreamReset::from_frame(&frame));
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
        self.closing.notify_waiters();
        for (_, slot) in self.streams().drain() {
            let _ = slot.reset.send(StreamReset::CarrierClosed);
        }
    }

    fn allocate(&self) -> Result<(StreamId, Channels), TransportError> {
        // Do not insert a stream after close has drained the map.
        let mut streams = self.streams();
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
        let (reset, reset_rx) = oneshot::channel();
        let credit = Arc::new(Semaphore::new(INITIAL_WINDOW as usize));
        streams.insert(
            id,
            Slot {
                inbound,
                reset,
                credit: credit.clone(),
            },
        );
        Ok((
            id,
            Channels {
                inbound: inbound_rx,
                reset: reset_rx,
                credit,
            },
        ))
    }

    fn remove(&self, id: StreamId) -> bool {
        self.streams().remove(&id).is_some()
    }
}

// DuplexStream gives the pump EOF for both shutdown() and drop(). Only dropping
// the whole client should also cancel an outstanding response (GH-312).
struct ClientStream {
    _lifetime: oneshot::Sender<()>,
    io: DuplexStream,
}

impl AsyncRead for ClientStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for ClientStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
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
            // Register before checking the flag so a concurrent close cannot be lost.
            let closing = self.mux.closing.notified();
            if self.mux.closed.load(Ordering::SeqCst) {
                return Err(TransportError::Closed);
            }
            // No cancellation point between inserting the slot and starting its pump.
            let permit = tokio::select! {
                biased;
                result = self.mux.outbox.reserve() => result.map_err(|_| TransportError::Closed)?,
                () = closing => return Err(TransportError::Closed),
            };
            let (id, channels) = self.mux.allocate()?;
            permit.send(Frame::open(id, Target::Docker));
            let (io, far) = tokio::io::duplex(PIPE_BUFFER);
            let (lifetime, dropped) = oneshot::channel();
            tokio::spawn(pump(self.mux.clone(), id, far, channels, dropped));
            Ok(Box::new(ClientStream {
                _lifetime: lifetime,
                io,
            }) as crate::engine::EngineStream)
        })
    }
}

async fn pump(
    mux: Arc<Mux>,
    id: StreamId,
    far: DuplexStream,
    channels: Channels,
    dropped: oneshot::Receiver<()>,
) {
    let Channels {
        mut inbound,
        reset,
        credit,
    } = channels;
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
            }
        }
        Err(io::ErrorKind::ConnectionReset.into())
    };
    // FIN must follow queued bytes. Reset and cancellation must interrupt
    // either direction even while waiting for credit or a blocked client.
    let result = tokio::select! {
        biased;
        reason = reset => Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            reason.unwrap_or(StreamReset::CarrierClosed),
        )),
        () = outbox.closed() => Err(io::Error::from(io::ErrorKind::ConnectionReset)),
        _ = dropped => Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
        result = async { tokio::try_join!(to_agent, from_agent) } => result,
    };
    let active = mux.remove(id);
    if let Err(e) = result {
        debug!(stream = %id, error = %e, "mux stream aborted");
        if active && e.kind() != io::ErrorKind::ConnectionReset {
            // Release the slot before waiting for a busy writer. A wedged
            // carrier must never hold a cancelled connection indefinitely.
            let reset = Frame::rst(id, ResetCode::Aborted, &e.to_string());
            let _ = timeout(Duration::from_secs(1), outbox.send(reset)).await;
        }
    }
}

async fn send(outbox: &Outbox, frame: Frame) -> io::Result<()> {
    outbox
        .send(frame)
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn next(rx: &mut mpsc::Receiver<Frame>) -> Frame {
        timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn assert_pending(connect: &mut ConnectFuture<'_>) {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(connect.as_mut().poll(&mut cx).is_pending());
    }

    #[tokio::test]
    async fn cancelling_a_blocked_connect_never_leaves_a_slot_or_open_frame() {
        let (outbox, mut wire) = mpsc::channel(1);
        outbox.send(Frame::ping(7)).await.unwrap();
        let mux = Mux::new(outbox);
        let transport = StdioMuxTransport::new(mux.clone());
        for _ in 0..8 {
            assert_pending(&mut transport.connect());
        }
        assert_eq!(mux.open_streams(), 0);
        assert_eq!(next(&mut wire).await.kind, FrameKind::Ping);
        assert!(wire.try_recv().is_err());
        let _stream = transport.connect().await.unwrap();
        let frame = next(&mut wire).await;
        assert_eq!(frame.kind, FrameKind::Open);
        assert_eq!(frame.stream, StreamId(1));
        mux.close();
    }

    #[tokio::test]
    async fn closing_a_full_mux_rejects_pending_and_future_connections() {
        let (outbox, _wire) = mpsc::channel(1);
        outbox.send(Frame::ping(7)).await.unwrap();
        let mux = Mux::new(outbox);
        let transport = StdioMuxTransport::new(mux.clone());
        let mut waiting = transport.connect();
        assert_pending(&mut waiting);
        mux.close();
        for connect in [waiting, transport.connect()] {
            assert!(matches!(
                timeout(Duration::from_secs(1), connect).await,
                Ok(Err(TransportError::Closed)),
            ));
        }
        assert_eq!(mux.open_streams(), 0);
    }

    #[tokio::test]
    async fn dropping_a_client_aborts_a_stream_even_without_credit() {
        for exhaust_credit in [false, true] {
            let (outbox, mut wire) = mpsc::channel(8);
            let mux = Mux::new(outbox);
            let transport = StdioMuxTransport::new(mux.clone());
            let mut stream = transport.connect().await.unwrap();
            let id = next(&mut wire).await.stream;
            if exhaust_credit {
                mux.streams()[&id]
                    .credit
                    .forget_permits(INITIAL_WINDOW as usize);
                stream.write_all(b"request").await.unwrap();
                tokio::task::yield_now().await;
            }
            drop(stream);
            let reset = next(&mut wire).await;
            assert_eq!(reset.stream, id);
            assert_eq!(reset.kind, FrameKind::Rst);
            assert_eq!(reset.reset().unwrap().0, ResetCode::Aborted);
            assert_eq!(mux.open_streams(), 0);
        }
    }

    #[tokio::test]
    async fn dropping_a_client_releases_the_slot_before_the_writer_catches_up() {
        let (outbox, mut wire) = mpsc::channel(1);
        let mux = Mux::new(outbox);
        let transport = StdioMuxTransport::new(mux.clone());
        drop(transport.connect().await.unwrap());
        timeout(Duration::from_secs(1), async {
            while mux.open_streams() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let open = next(&mut wire).await;
        assert_eq!(open.kind, FrameKind::Open);
        let abort = next(&mut wire).await;
        assert_eq!(abort.stream, open.stream);
        assert_eq!(abort.reset().unwrap().0, ResetCode::Aborted);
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
        let (id, mut channels) = mux.allocate().unwrap();
        mux.deliver(Frame::rst(id, ResetCode::ConnectFailed, "no docker.sock"));
        match channels.reset.try_recv() {
            Ok(StreamReset::Agent { code, reason }) => {
                assert_eq!(code, ResetCode::ConnectFailed);
                assert_eq!(reason, "no docker.sock");
            }
            _ => panic!("expected a typed reset"),
        }

        let (_, mut channels) = mux.allocate().unwrap();
        mux.close();
        assert!(matches!(
            channels.reset.try_recv(),
            Ok(StreamReset::CarrierClosed),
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
    async fn a_reset_cancels_a_blocked_write_even_with_both_endpoints_alive() {
        for close_carrier in [false, true] {
            let (outbox, mut wire) = mpsc::channel(64);
            let mux = Mux::new(outbox);
            let (id, channels) = mux.allocate().unwrap();
            let (_client, far) = tokio::io::duplex(PIPE_BUFFER);
            let (_lifetime, dropped) = oneshot::channel();
            let task = tokio::spawn(pump(mux.clone(), id, far, channels, dropped));
            for _ in 0..=PIPE_BUFFER / MAX_DATA_LEN {
                mux.deliver(Frame::data(id, vec![1; MAX_DATA_LEN]));
            }
            for _ in 0..PIPE_BUFFER / MAX_DATA_LEN {
                assert_eq!(next(&mut wire).await.kind, FrameKind::Window);
            }
            if close_carrier {
                mux.close();
            } else {
                mux.deliver(Frame::rst(id, ResetCode::Aborted, "gone"));
            }
            timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(mux.open_streams(), 0);
            assert!(wire.is_empty(), "a reset never answers another reset");
        }
    }

    #[tokio::test]
    async fn a_half_closed_stream_releases_its_pump_when_the_writer_exits() {
        let (outbox, wire) = mpsc::channel(1);
        let mux = Mux::new(outbox);
        let (id, channels) = mux.allocate().unwrap();
        let (mut client, far) = tokio::io::duplex(128);
        let (_lifetime, dropped) = oneshot::channel();
        let task = tokio::spawn(pump(mux.clone(), id, far, channels, dropped));
        mux.deliver(Frame::fin(id));
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        // The client has received FIN but may never close its own write end.
        mux.close();
        drop(wire);
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(client.write_all(b"x").await.is_err());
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
