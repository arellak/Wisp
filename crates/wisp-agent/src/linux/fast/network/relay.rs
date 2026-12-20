//! The listening socket belongs to the single-use namespace. Only the outgoing
//! socket is opened on the agent's private Fast loopback. No addresses from
//! the image or from the request are used to choose the destination.

use std::{
    fs::File,
    io,
    net::{Ipv4Addr, TcpListener as Listener},
    os::fd::AsFd,
    thread,
};

use rustix::thread::{LinkNameSpaceType, move_into_link_name_space};
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
};

const ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const MAX_CONNECTIONS: usize = 8;

pub(super) fn listen(namespace: &File, port: u16) -> io::Result<Listener> {
    // Never setns on the carrier or a reusable blocking worker.
    thread::scope(|scope| {
        thread::Builder::new()
            .spawn_scoped(scope, || {
                move_into_link_name_space(namespace.as_fd(), Some(LinkNameSpaceType::Network))?;
                let socket = Listener::bind((ADDRESS, port))?;
                socket.set_nonblocking(true)?;
                Ok(socket)
            })?
            .join()
            .map_err(|_| io::Error::other("peer listener worker failed"))?
    })
}

pub(super) struct Relay {
    stop: oneshot::Sender<()>,
    worker: JoinHandle<io::Result<()>>,
}

impl Relay {
    pub(super) fn start(listener: Listener, port: u16) -> io::Result<Self> {
        let listener = TcpListener::from_std(listener)?;
        let (stop, closed) = oneshot::channel();
        let worker = tokio::spawn(serve(listener, port, closed));
        Ok(Self { stop, worker })
    }

    pub(super) async fn close(self) -> io::Result<()> {
        let _ = self.stop.send(());
        self.worker.await.map_err(io::Error::other)?
    }
}

async fn serve(
    listener: TcpListener,
    port: u16,
    mut stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    let mut connections = JoinSet::new();
    let result = loop {
        tokio::select! {
            biased;
            _ = &mut stop => break Ok(()),
            done = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = done {
                    break Err(io::Error::other(error));
                }
            }
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                match accepted {
                    Ok((mut task, _)) => {
                        connections.spawn(async move {
                            // A refused or interrupted connection belongs to this
                            // client. Never retry a write or change its destination.
                            if let Ok(mut service) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
                                let _ = copy_bidirectional(&mut task, &mut service).await;
                            }
                        });
                    }
                    Err(error) if matches!(error.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted) => continue,
                    Err(error) => break Err(error),
                }
            }
        }
    };
    drop(listener);
    connections.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::timeout,
    };

    use super::*;

    #[tokio::test]
    async fn relay_preserves_binary_data_and_closes_both_sides_before_returning() {
        let service = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let listener = Listener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = Relay::start(listener, service.local_addr().unwrap().port()).unwrap();
        timeout(Duration::from_secs(3), async {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let (mut server, _) = service.accept().await.unwrap();
            let mut buf = [0; 3];
            client.write_all(&[0, 1, 255]).await.unwrap();
            server.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, [0, 1, 255]);
            server.write_all(b"ack").await.unwrap();
            client.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ack");
            relay.close().await.unwrap();
            assert_eq!(client.read(&mut buf).await.unwrap(), 0);
            assert_eq!(server.read(&mut buf).await.unwrap(), 0);
            assert!(TcpStream::connect(addr).await.is_err());
        })
        .await
        .unwrap();
    }
}
