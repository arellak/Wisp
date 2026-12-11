//! The Docker API data path over AF_VSOCK (ADR-011). Works the same under WSL and an own VM.

use std::{io, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional_with_sizes},
    net::UnixStream,
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};
use tokio_vsock::{VMADDR_CID_ANY, VMADDR_CID_HOST, VsockAddr, VsockListener, VsockStream};
use wisp_agent_proto::{PREAMBLE_LEN, Preamble, PreambleKind, Token, daemon::DOCKER_SOCKET};

use crate::{
    control_auth::{CONTROL_AUTH_TIMEOUT, authenticate},
    log::Logger,
};

const PREAMBLE_TIMEOUT: Duration = Duration::from_secs(2);
const COPY_BUFFER: usize = 256 * 1024;

pub fn listen(
    port: u32,
    token: Token,
    probe_ack: Vec<u8>,
    logger: Logger,
) -> io::Result<JoinHandle<()>> {
    let listener = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, port))?;
    let shared = Arc::new((token, probe_ack));
    Ok(tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) if peer.cid() == VMADDR_CID_HOST => {
                    tokio::spawn(serve_connection(stream, shared.clone()));
                }
                Ok((_, peer)) => {
                    logger.warn(format!(
                        "rejected a vsock connection from cid {}",
                        peer.cid(),
                    ));
                }
                Err(e) => {
                    logger.warn(format!("vsock accept failed: {e}"));
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }))
}

async fn serve_connection(mut stream: VsockStream, shared: Arc<(Token, Vec<u8>)>) {
    let (token, probe_ack) = &*shared;
    let mut preamble = [0; PREAMBLE_LEN];
    if !matches!(
        timeout(PREAMBLE_TIMEOUT, stream.read_exact(&mut preamble)).await,
        Ok(Ok(_)),
    ) {
        return;
    }
    let Ok(preamble) = Preamble::decode(&preamble) else {
        return;
    };
    if !token.ct_eq(&preamble.token) {
        return;
    }
    match preamble.kind {
        PreambleKind::Probe => {
            let _ = stream.write_all(probe_ack).await;
            let _ = AsyncWriteExt::shutdown(&mut stream).await;
        }
        PreambleKind::Control => {}
        PreambleKind::Data => {
            let Ok(mut docker) = UnixStream::connect(DOCKER_SOCKET).await else {
                return;
            };
            let _ =
                copy_bidirectional_with_sizes(&mut stream, &mut docker, COPY_BUFFER, COPY_BUFFER)
                    .await;
        }
    }
}

/// For `--control vsock:<port>`: the first host connection that presents the control secret
/// carries the control channel. Handshakes run concurrently, so a silent peer cannot delay wispd.
pub async fn accept_control(port: u32, secret: Token, logger: &Logger) -> io::Result<VsockStream> {
    let listener = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, port))?;
    let secret = Arc::new(secret);
    let mut handshakes = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (mut stream, peer) = accepted?;
                if peer.cid() != VMADDR_CID_HOST {
                    logger.warn(format!(
                        "rejected a control connection from cid {}",
                        peer.cid(),
                    ));
                    continue;
                }
                let secret = secret.clone();
                handshakes.spawn(async move {
                    authenticate(&mut stream, &secret, CONTROL_AUTH_TIMEOUT)
                        .await
                        .map(|()| stream)
                });
            }
            Some(done) = handshakes.join_next() => match done {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(e)) => logger.warn(format!("rejected a control connection: {e}")),
                Err(e) => logger.warn(format!("control handshake failed: {e}")),
            },
        }
    }
}
