//! Docker connections carried as mux streams (the stdio fallback of ADR-011).

use std::{collections::HashMap, future::Future, io, sync::Arc};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Semaphore, mpsc},
    task::JoinHandle,
};
use wisp_agent_proto::{
    Frame, FrameKind, INITIAL_WINDOW, MAX_DATA_LEN, ResetCode, StreamId, Target,
};

use crate::carrier::Outbox;

pub trait Connector: Clone + Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Send + Unpin + 'static;
    fn connect(&self, target: Target) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

enum Inbound {
    Data(Vec<u8>),
    Fin,
}

struct Handle {
    inbound: mpsc::UnboundedSender<Inbound>,
    credit: Arc<Semaphore>,
    task: JoinHandle<()>,
}

pub struct Streams<C: Connector> {
    connector: C,
    outbox: Outbox,
    open: HashMap<StreamId, Handle>,
    finished_tx: mpsc::UnboundedSender<StreamId>,
    finished_rx: mpsc::UnboundedReceiver<StreamId>,
}

impl<C: Connector> Streams<C> {
    pub fn new(connector: C, outbox: Outbox) -> Self {
        let (finished_tx, finished_rx) = mpsc::unbounded_channel();
        Self {
            connector,
            outbox,
            open: HashMap::new(),
            finished_tx,
            finished_rx,
        }
    }

    pub fn len(&self) -> usize {
        self.open.len()
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// Resolves when a stream task is done; the caller passes the id to [`Self::remove`].
    pub async fn next_finished(&mut self) -> StreamId {
        match self.finished_rx.recv().await {
            Some(id) => id,
            None => std::future::pending().await,
        }
    }

    pub fn remove(&mut self, id: StreamId) {
        self.open.remove(&id);
    }

    pub async fn handle(&mut self, frame: Frame) {
        let id = frame.stream;
        match frame.kind {
            FrameKind::Open => self.open_stream(frame).await,
            FrameKind::Data => {
                let delivered = frame.payload.len() <= MAX_DATA_LEN
                    && self
                        .open
                        .get(&id)
                        .is_some_and(|h| h.inbound.send(Inbound::Data(frame.payload)).is_ok());
                if !delivered {
                    self.reset(id, ResetCode::UnknownStream, "no such stream")
                        .await;
                }
            }
            FrameKind::Fin => {
                if let Some(handle) = self.open.get(&id) {
                    let _ = handle.inbound.send(Inbound::Fin);
                }
            }
            FrameKind::Rst => {
                if let Some(handle) = self.open.remove(&id) {
                    handle.task.abort();
                }
            }
            FrameKind::Window => {
                if let (Some(handle), Ok(increment)) =
                    (self.open.get(&id), frame.window_increment())
                {
                    handle.credit.add_permits(increment as usize);
                }
            }
            FrameKind::Ping | FrameKind::Pong => {}
        }
    }

    pub fn abort_all(&mut self) {
        for (_, handle) in self.open.drain() {
            handle.task.abort();
        }
    }

    async fn open_stream(&mut self, frame: Frame) {
        let id = frame.stream;
        if id.is_control() || self.open.contains_key(&id) {
            self.reset(id, ResetCode::Protocol, "stream id in use")
                .await;
            return;
        }
        let Ok(Some(target)) = frame.target() else {
            self.reset(id, ResetCode::UnknownTarget, "unknown target")
                .await;
            return;
        };
        let (inbound, inbound_rx) = mpsc::unbounded_channel();
        let credit = Arc::new(Semaphore::new(INITIAL_WINDOW as usize));
        let task = tokio::spawn(run_stream(
            id,
            self.connector.clone(),
            target,
            inbound_rx,
            credit.clone(),
            self.outbox.clone(),
            self.finished_tx.clone(),
        ));
        self.open.insert(
            id,
            Handle {
                inbound,
                credit,
                task,
            },
        );
    }

    async fn reset(&self, id: StreamId, code: ResetCode, reason: &str) {
        let _ = self.outbox.send(Frame::rst(id, code, reason)).await;
    }
}

async fn run_stream<C: Connector>(
    id: StreamId,
    connector: C,
    target: Target,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    credit: Arc<Semaphore>,
    outbox: Outbox,
    finished: mpsc::UnboundedSender<StreamId>,
) {
    let result = async {
        let stream = match connector.connect(target).await {
            Ok(stream) => stream,
            Err(e) => {
                let reason = format!("cannot connect {}: {e}", target.as_str());
                outbox
                    .send(Frame::rst(id, ResetCode::ConnectFailed, &reason))
                    .await
                    .ok();
                return Ok(());
            }
        };
        let (mut read, mut write) = tokio::io::split(stream);
        let upstream = async {
            while let Some(message) = inbound.recv().await {
                match message {
                    Inbound::Data(bytes) => {
                        write.write_all(&bytes).await?;
                        let window = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                        outbox.send(Frame::window(id, window)).await.ok();
                    }
                    Inbound::Fin => {
                        write.shutdown().await?;
                        break;
                    }
                }
            }
            io::Result::Ok(())
        };
        let downstream = async {
            let mut buf = vec![0; MAX_DATA_LEN];
            loop {
                let n = read.read(&mut buf).await?;
                if n == 0 {
                    outbox.send(Frame::fin(id)).await.ok();
                    return io::Result::Ok(());
                }
                let permits = u32::try_from(n).unwrap_or(u32::MAX);
                match credit.acquire_many(permits).await {
                    Ok(permit) => permit.forget(),
                    Err(_) => return Ok(()),
                }
                outbox.send(Frame::data(id, buf[..n].to_vec())).await.ok();
            }
        };
        tokio::try_join!(upstream, downstream).map(drop)
    }
    .await;
    if let Err(e) = result {
        let _ = outbox
            .send(Frame::rst(id, ResetCode::Aborted, &e.to_string()))
            .await;
    }
    let _ = finished.send(id);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{DuplexStream, duplex};

    use super::*;
    use crate::carrier::{spawn_reader, spawn_writer};

    #[derive(Clone)]
    struct Echo;

    impl Connector for Echo {
        type Stream = DuplexStream;

        async fn connect(&self, _: Target) -> io::Result<DuplexStream> {
            let (near, mut far) = duplex(4096);
            tokio::spawn(async move {
                let mut request = Vec::new();
                far.read_to_end(&mut request).await.unwrap();
                far.write_all(b"echo:").await.unwrap();
                far.write_all(&request).await.unwrap();
            });
            Ok(near)
        }
    }

    #[derive(Clone)]
    struct Refuse;

    impl Connector for Refuse {
        type Stream = DuplexStream;

        async fn connect(&self, _: Target) -> io::Result<DuplexStream> {
            Err(io::ErrorKind::ConnectionRefused.into())
        }
    }

    async fn collect(
        inbox: &mut mpsc::Receiver<Result<Frame, crate::carrier::CarrierError>>,
        until: impl Fn(&Frame) -> bool,
    ) -> Vec<Frame> {
        let mut frames = Vec::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let stop = until(&frame);
            frames.push(frame);
            if stop {
                return frames;
            }
        }
    }

    #[tokio::test]
    async fn pipelined_open_data_fin_round_trip() {
        let (a, b) = duplex(1 << 20);
        let (outbox, _writer) = spawn_writer(a);
        let mut inbox = spawn_reader(b);
        let mut streams = Streams::new(Echo, outbox);
        let id = StreamId(1);
        streams.handle(Frame::open(id, Target::Docker)).await;
        streams
            .handle(Frame::data(id, b"GET /_ping".to_vec()))
            .await;
        streams.handle(Frame::fin(id)).await;

        let frames = collect(&mut inbox, |f| f.kind == FrameKind::Fin).await;
        let body: Vec<u8> = frames
            .iter()
            .filter(|f| f.kind == FrameKind::Data)
            .flat_map(|f| f.payload.clone())
            .collect();
        assert_eq!(body, b"echo:GET /_ping");
        let credited: u32 = frames
            .iter()
            .filter(|f| f.kind == FrameKind::Window)
            .map(|f| f.window_increment().unwrap())
            .sum();
        assert_eq!(credited, 10);
        assert_eq!(streams.next_finished().await, id);
        streams.remove(id);
        assert!(streams.is_empty());
    }

    #[tokio::test]
    async fn failed_connect_and_unknown_streams_are_reset() {
        let (a, b) = duplex(1 << 20);
        let (outbox, _writer) = spawn_writer(a);
        let mut inbox = spawn_reader(b);
        let mut streams = Streams::new(Refuse, outbox);
        streams
            .handle(Frame::open(StreamId(1), Target::Docker))
            .await;
        let rst = collect(&mut inbox, |f| f.kind == FrameKind::Rst).await;
        assert_eq!(rst[0].reset().unwrap().0, ResetCode::ConnectFailed);

        streams
            .handle(Frame::data(StreamId(9), b"x".to_vec()))
            .await;
        let rst = collect(&mut inbox, |f| f.kind == FrameKind::Rst).await;
        assert_eq!(rst[0].stream, StreamId(9));
        assert_eq!(rst[0].reset().unwrap().0, ResetCode::UnknownStream);

        streams
            .handle(Frame::new(StreamId(3), FrameKind::Open, b"ssh".to_vec()))
            .await;
        let rst = collect(&mut inbox, |f| f.kind == FrameKind::Rst).await;
        assert_eq!(rst[0].reset().unwrap().0, ResetCode::UnknownTarget);
    }
}
