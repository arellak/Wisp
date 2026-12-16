//! Unary TTRPC. Each connection has one reader and one serialized writer.
//! A slow Wait never holds the task state or the writer.

use std::{io, sync::Arc, time::Duration};

use prost::Message;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};

use super::wire::{Exit, Request, Response, Status};

const MAX_FRAME: usize = 4 << 20;
const MAX_PENDING: usize = 256;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
pub const REQUEST: u8 = 1;
pub const RESPONSE: u8 = 2;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub code: i32,
    message: String,
}

impl Error {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(3, message)
    }

    pub fn missing(message: impl Into<String>) -> Self {
        Self::new(5, message)
    }

    pub fn state(message: impl Into<String>) -> Self {
        Self::new(9, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(12, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(13, message)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::internal(error.to_string())
    }
}

#[cfg(target_os = "linux")]
impl From<rustix::io::Errno> for Error {
    fn from(error: rustix::io::Errno) -> Self {
        io::Error::from(error).into()
    }
}

impl From<prost::DecodeError> for Error {
    fn from(error: prost::DecodeError) -> Self {
        Self::invalid(format!("invalid protobuf: {error}"))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub struct Call {
    pub request: Request,
    pub reply: oneshot::Sender<Result<Reply>>,
}

pub enum Reply {
    Complete(Vec<u8>),
    Wait(watch::Receiver<Option<Exit>>),
    Shutdown(oneshot::Sender<()>),
}

impl Reply {
    pub fn encode(message: impl Message) -> Self {
        Self::Complete(message.encode_to_vec())
    }

    pub fn empty() -> Self {
        Self::Complete(Vec::new())
    }
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid unary TTRPC frame")
}

pub async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
    kind: u8,
) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0; 10];
    reader.read_exact(&mut header).await?;
    let (fields, _) = header.as_chunks::<4>();
    let len = u32::from_be_bytes(fields[0]) as usize;
    let id = u32::from_be_bytes(fields[1]);
    let message_type = header[8];
    let flags = header[9];
    if len > MAX_FRAME || id & 1 == 0 || message_type != kind || flags & !1 != 0 {
        return Err(invalid_frame());
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await?;
    Ok((id, body))
}

pub async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    id: u32,
    kind: u8,
    message: impl Message,
) -> io::Result<()> {
    let len = message.encoded_len();
    if len > MAX_FRAME {
        return Err(invalid_frame());
    }
    let mut frame = Vec::with_capacity(len + 10);
    frame.extend_from_slice(&(len as u32).to_be_bytes());
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&[kind, 0]);
    message.encode(&mut frame).map_err(|_| invalid_frame())?;
    writer.write_all(&frame).await
}

fn response(result: Result<Vec<u8>>) -> Response {
    match result {
        Ok(payload) => Response {
            status: Some(Status::default()),
            payload,
        },
        Err(error) => Response {
            status: Some(Status {
                code: error.code,
                message: error.message,
            }),
            payload: Vec::new(),
        },
    }
}

async fn wait_for_exit(
    mut receiver: watch::Receiver<Option<Exit>>,
    deadline: Option<Instant>,
) -> Result<Vec<u8>> {
    let ready = receiver.wait_for(Option::is_some);
    let status = match deadline {
        Some(end) => timeout_at(end, ready)
            .await
            .map_err(|_| Error::new(4, "wait deadline exceeded"))?,
        None => ready.await,
    };
    status
        .ok()
        .and_then(|value| value.as_ref().map(Message::encode_to_vec))
        .ok_or_else(|| Error::missing("process removed before it was started"))
}

async fn answer(
    reply: oneshot::Receiver<Result<Reply>>,
    deadline: Option<Instant>,
) -> Result<(Vec<u8>, Option<oneshot::Sender<()>>)> {
    match reply
        .await
        .map_err(|_| Error::new(14, "runtime shutting down"))??
    {
        Reply::Complete(bytes) => Ok((bytes, None)),
        Reply::Wait(receiver) => Ok((wait_for_exit(receiver, deadline).await?, None)),
        Reply::Shutdown(ack) => Ok((Vec::new(), Some(ack))),
    }
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &Mutex<W>,
    id: u32,
    result: Result<Vec<u8>>,
) -> io::Result<()> {
    let mut writer = writer.lock().await;
    timeout(
        WRITE_TIMEOUT,
        write_frame(&mut *writer, id, RESPONSE, response(result)),
    )
    .await?
}

/// Dispatch in receive order. Closing a connection cancels its waiters, but
/// already submitted process mutations still run to completion in the task.
pub async fn serve(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    calls: mpsc::Sender<Call>,
) -> io::Result<()> {
    let (mut reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(Mutex::new(writer));
    let mut replies = JoinSet::<io::Result<()>>::new();
    loop {
        // Keep the frame future alive across completed writers. Cancelling a
        // partial read would desynchronize all following requests.
        let frame = read_frame(&mut reader, REQUEST);
        tokio::pin!(frame);
        let (id, bytes) = loop {
            tokio::select! {
                biased;
                Some(done) = replies.join_next(), if !replies.is_empty() => {
                    done.map_err(io::Error::other)??;
                }
                next = &mut frame => break next?,
            }
        };
        let request = match Request::decode(bytes.as_slice()) {
            Ok(request) => request,
            Err(error) => {
                write_response(&writer, id, Err(error.into())).await?;
                continue;
            }
        };
        if replies.len() >= MAX_PENDING {
            write_response(&writer, id, Err(Error::new(8, "too many pending calls"))).await?;
            continue;
        }
        let deadline = u64::try_from(request.timeout_nano)
            .ok()
            .filter(|&nanos| nanos > 0)
            .and_then(|nanos| Instant::now().checked_add(Duration::from_nanos(nanos)));
        let (reply, result) = oneshot::channel();
        calls
            .send(Call { request, reply })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "task stopped"))?;
        let writer = Arc::clone(&writer);
        replies.spawn(async move {
            let (payload, ack) = match answer(result, deadline).await {
                Ok((payload, ack)) => (Ok(payload), ack),
                Err(error) => (Err(error), None),
            };
            write_response(&writer, id, payload).await?;
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, duplex};

    async fn call(client: &mut DuplexStream, id: u32, method: &str) {
        let request = Request {
            service: "containerd.task.v3.Task".into(),
            method: method.into(),
            ..Default::default()
        };
        write_frame(client, id, REQUEST, request).await.unwrap();
    }

    async fn receive(client: &mut DuplexStream, expected_id: u32) -> Response {
        let (id, bytes) = timeout(Duration::from_secs(2), read_frame(client, RESPONSE))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, expected_id);
        Response::decode(bytes.as_slice()).unwrap()
    }

    #[tokio::test]
    async fn wait_and_kill_can_share_the_same_socket() {
        let (mut client, stream) = duplex(1024);
        let (tx, mut calls) = mpsc::channel(4);
        let server = tokio::spawn(serve(stream, tx));
        call(&mut client, 1, "Wait").await;
        call(&mut client, 3, "Kill").await;
        let (exit, watch) = watch::channel(None);
        let first = calls.recv().await.unwrap();
        assert_eq!(first.request.method, "Wait");
        assert!(first.reply.send(Ok(Reply::Wait(watch))).is_ok());
        let next = calls.recv().await.unwrap();
        assert_eq!(next.request.method, "Kill");
        assert!(next.reply.send(Ok(Reply::empty())).is_ok());
        assert_eq!(receive(&mut client, 3).await.status.unwrap().code, 0);
        exit.send(Some(Exit {
            exit_status: 143,
            exited_at: None,
        }))
        .unwrap();
        drop(exit);
        let reply = receive(&mut client, 1).await;
        assert_eq!(
            Exit::decode(reply.payload.as_slice()).unwrap().exit_status,
            143,
        );
        drop(client);
        assert!(server.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn fragmented_headers_keep_adjacent_frames_separate() {
        let (mut client, mut server) = duplex(1);
        let send = async move {
            call(&mut client, 0x0102_0305, "Start").await;
            call(&mut client, 0x0102_0307, "Wait").await;
        };
        let receive = async {
            for (id, method) in [(0x0102_0305, "Start"), (0x0102_0307, "Wait")] {
                let (stream_id, bytes) = read_frame(&mut server, REQUEST).await.unwrap();
                assert_eq!(stream_id, id);
                assert_eq!(Request::decode(bytes.as_slice()).unwrap().method, method);
            }
        };
        tokio::join!(send, receive);
    }

    #[tokio::test]
    async fn oversized_or_streaming_frames_never_read_a_body() {
        for header in [
            [0, 64, 0, 1, 0, 0, 0, 1, 1, 0],
            [0, 0, 0, 1, 0, 0, 0, 1, 1, 2],
            [0, 0, 0, 1, 0, 0, 0, 2, 1, 0],
            [0, 0, 0, 1, 0, 0, 0, 1, 2, 0],
        ] {
            let error = read_frame(&mut header.as_slice(), REQUEST)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn client_timeout_does_not_consume_the_exit_record() {
        let (sender, receiver) = watch::channel(None);
        let first = wait_for_exit(receiver.clone(), Some(Instant::now())).await;
        assert_eq!(first.unwrap_err().code, 4);
        let exit = Exit {
            exit_status: 42,
            exited_at: None,
        };
        sender.send(Some(exit)).unwrap();
        assert_eq!(wait_for_exit(receiver, None).await.unwrap(), [8, 42]);
    }
}
