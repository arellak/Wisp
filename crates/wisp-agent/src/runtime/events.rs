//! Publish in task order on one reusable TTRPC connection. In particular,
//! a fast exec must never publish its exit before its start.

use std::{
    io::{self, Write},
    time::{Duration, SystemTime},
};

use prost::Message;
use prost_types::Timestamp;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
};
#[cfg(target_os = "linux")]
use tokio::{
    net::UnixStream,
    time::{sleep, timeout},
};

use super::{
    rpc::{self, REQUEST, RESPONSE},
    wire::{self, Envelope, Forward, KeyValue, Request, Response},
};

pub fn now() -> Timestamp {
    SystemTime::now().into()
}

pub struct Events {
    namespace: String,
    tx: mpsc::Sender<Envelope>,
}

impl Events {
    pub fn channel(namespace: &str) -> (Self, mpsc::Receiver<Envelope>) {
        let (tx, rx) = mpsc::channel(128);
        (
            Self {
                namespace: namespace.into(),
                tx,
            },
            rx,
        )
    }

    pub async fn emit(&self, topic: &str, name: &str, message: impl Message) {
        let envelope = Envelope {
            timestamp: Some(now()),
            namespace: self.namespace.clone(),
            topic: format!("/tasks/{topic}"),
            event: Some(wire::any(&format!("containerd.events.{name}"), message)),
        };
        if self.tx.send(envelope).await.is_err() {
            let _ = writeln!(
                io::stderr(),
                "Wisp runtime event publisher stopped before {name}",
            );
        }
    }
}

const FORWARD_TIMEOUT: Duration = Duration::from_secs(2);

async fn forward(
    stream: &mut (impl AsyncWrite + AsyncRead + Unpin),
    id: u32,
    envelope: &Envelope,
) -> io::Result<()> {
    let request = Request {
        service: "containerd.services.events.ttrpc.v1.Events".into(),
        method: "Forward".into(),
        payload: Forward {
            envelope: Some(envelope.clone()),
        }
        .encode_to_vec(),
        timeout_nano: FORWARD_TIMEOUT.as_nanos() as i64,
        metadata: vec![KeyValue {
            key: "containerd-namespace-ttrpc".into(),
            value: envelope.namespace.clone(),
        }],
    };
    rpc::write_frame(stream, id, REQUEST, request).await?;
    let (stream_id, bytes) = rpc::read_frame(stream, RESPONSE).await?;
    if stream_id != id {
        return Err(io::Error::other("event acknowledgment for wrong request"));
    }
    let response = Response::decode(bytes.as_slice()).map_err(io::Error::other)?;
    if let Some(status) = response.status
        && status.code != 0
    {
        return Err(io::Error::other(status.message));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub async fn publish(address: String, mut queue: mpsc::Receiver<Envelope>) {
    let mut socket = None;
    let mut id = 1u32;
    while let Some(event) = queue.recv().await {
        for delay in [0, 10, 50, 250, 1000, 2000] {
            if delay != 0 {
                sleep(Duration::from_millis(delay)).await;
            }
            let attempt = async {
                let stream = match &mut socket {
                    Some(stream) => stream,
                    None => {
                        id = 1;
                        socket.insert(UnixStream::connect(&address).await?)
                    }
                };
                forward(stream, id, &event).await
            };
            let result = timeout(FORWARD_TIMEOUT, attempt)
                .await
                .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut)));
            match result {
                Ok(()) => {
                    id = id.wrapping_add(2);
                    if id == 1 {
                        socket = None;
                    }
                    break;
                }
                Err(error) => {
                    socket = None;
                    // containerd also owns the read end of the log FIFO.
                    // A broken log pipe must never abort a reconnecting shim.
                    let _ = writeln!(
                        io::stderr(),
                        "Wisp runtime forwarding {}: {error}",
                        event.topic,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire::{Status, TaskExit};
    use super::*;

    #[tokio::test]
    async fn publisher_sends_containerd_event_type_namespace_and_process_identity() {
        let (events, mut rx) = Events::channel("moby");
        let exit = TaskExit {
            container_id: "container-1".into(),
            id: "exec-2".into(),
            pid: 40,
            exit_status: 143,
            exited_at: Some(now()),
        };
        events.emit("exit", "TaskExit", exit.clone()).await;
        let envelope = rx.recv().await.unwrap();
        let (mut client, mut server) = tokio::io::duplex(2048);
        let peer = async {
            let (id, body) = rpc::read_frame(&mut server, REQUEST).await.unwrap();
            assert_eq!(id, 3);
            let request = Request::decode(body.as_slice()).unwrap();
            assert_eq!(
                request.service,
                "containerd.services.events.ttrpc.v1.Events",
            );
            assert_eq!(request.method, "Forward");
            assert_eq!(request.metadata[0].value, "moby");
            let envelope = Forward::decode(request.payload.as_slice())
                .unwrap()
                .envelope
                .unwrap();
            assert_eq!(envelope.namespace, "moby");
            assert_eq!(envelope.topic, "/tasks/exit");
            let event = envelope.event.unwrap();
            assert_eq!(event.type_url, "containerd.events.TaskExit");
            assert_eq!(TaskExit::decode(event.value.as_slice()).unwrap(), exit);
            let ok = Response {
                status: Some(Status::default()),
                ..Default::default()
            };
            rpc::write_frame(&mut server, id, RESPONSE, ok)
                .await
                .unwrap();
        };
        let (sent, ()) = tokio::join!(forward(&mut client, 3, &envelope), peer);
        sent.unwrap();
    }
}
