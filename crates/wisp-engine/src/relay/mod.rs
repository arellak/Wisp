//! The Docker API relay (#26): one upstream connection per client connection, HTTP-aware
//! until a connection is hijacked, then a raw byte pipe in both directions.

mod activity;
pub mod http;
mod ping;
mod upstream;

use std::{future::Future, sync::Arc};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf},
    sync::{mpsc, oneshot},
};
use tracing::{debug, warn};
use wisp_platform::engine::EngineStream;

use crate::rewrite::{
    ApiRoute, BodyRewrite, DockerErrorBody, RequestRewriter, is_event_stream, is_heavy, is_ping,
    rewrite_body,
};
use http::{Framing, HttpError};

pub use activity::{Activity, Quiesced, RequestKind, Tracked, Usage};
pub use ping::PingCache;
pub use upstream::{EngineUpstream, StartPolicy, UpstreamError};

/// 256 KiB, the copy size that keeps hvsocket near 1 GB/s (ADR-011).
pub const COPY_BUFFER: usize = 256 * 1024;
/// Request bodies the rewriter inspects are buffered up to this size.
pub const MAX_REWRITE_BODY: usize = 16 * 1024 * 1024;

/// Whether dockerd can be reached now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Running,
    /// Stopped or starting; the next connection starts it (`engine.lazy_start`).
    OnDemand,
    Unavailable,
}

/// Opens a byte stream to dockerd, starting the engine first if needed.
pub trait Upstream: Send + Sync + 'static {
    fn connect(&self) -> impl Future<Output = Result<EngineStream, UpstreamError>> + Send;

    fn availability(&self) -> Availability {
        Availability::Running
    }
}

fn request_kind(head: &[u8]) -> RequestKind {
    match http::parse_request(head) {
        Ok(request) if is_ping(&request.method, &request.target) => RequestKind::Probe,
        Ok(request) if is_event_stream(&request.method, &request.target) => RequestKind::Observer,
        Ok(request) if is_heavy(&request.method, &request.target) => RequestKind::Heavy,
        _ => RequestKind::Usage,
    }
}

pub struct Relay<U> {
    upstream: U,
    rewriter: Arc<dyn RequestRewriter>,
    activity: Arc<Activity>,
    pings: Arc<PingCache>,
}

/// What the response side tells the request side after each response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Next,
    Raw,
    Close,
}

enum Exchange {
    Forwarded {
        head_request: bool,
        kind: RequestKind,
        verdict: oneshot::Sender<Verdict>,
    },
    Local {
        response: Vec<u8>,
        close: bool,
        verdict: oneshot::Sender<Verdict>,
    },
}

type ClientReader<C> = BufReader<ReadHalf<C>>;
type UpstreamReader = BufReader<ReadHalf<EngineStream>>;

fn docker_error(status: u16, message: &str, close: bool) -> Vec<u8> {
    let body = serde_json::to_string(&DockerErrorBody {
        message: message.to_owned(),
    })
    .unwrap_or_else(|_| r#"{"message":"internal error"}"#.to_owned());
    http::json_response(status, &body, close)
}

impl<U: Upstream> Relay<U> {
    pub fn new(upstream: U, rewriter: Arc<dyn RequestRewriter>) -> Self {
        Self {
            upstream,
            rewriter,
            activity: Arc::default(),
            pings: Arc::default(),
        }
    }

    pub fn activity(&self) -> Arc<Activity> {
        self.activity.clone()
    }

    /// Serves one client connection until either side closes it.
    pub async fn serve<C>(&self, client: C)
    where
        C: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut client_read = BufReader::with_capacity(COPY_BUFFER, client_read);
        let mut first = match http::read_head(&mut client_read).await {
            Ok(Some(head)) => head,
            Ok(None) => return,
            Err(e) => {
                debug!(error = %e, "unreadable first request");
                let _ = client_write
                    .write_all(&docker_error(400, &e.to_string(), true))
                    .await;
                return;
            }
        };
        while let Some(answer) = self.answer_ping(&first) {
            if client_write.write_all(&answer).await.is_err() || client_write.flush().await.is_err()
            {
                return;
            }
            first = match http::read_head(&mut client_read).await {
                Ok(Some(head)) => head,
                Ok(None) | Err(_) => return,
            };
        }
        let request = self.activity.enter(request_kind(&first)).await;
        let upstream = match self.upstream.connect().await {
            Ok(upstream) => upstream,
            Err(e) => {
                warn!(error = %e, "cannot reach the engine for a Docker API client");
                let _ = client_write
                    .write_all(&docker_error(e.status(), &e.to_string(), true))
                    .await;
                return;
            }
        };
        let (upstream_read, upstream_write) = tokio::io::split(upstream);
        let upstream_read = BufReader::with_capacity(COPY_BUFFER, upstream_read);
        let (exchanges, pending) = mpsc::channel(1);
        let requests = forward_requests(
            (first, request),
            client_read,
            upstream_write,
            self.rewriter.clone(),
            exchanges,
            self.activity.clone(),
        );
        let responses = forward_responses(
            pending,
            upstream_read,
            client_write,
            self.activity.clone(),
            self.pings.clone(),
        );
        tokio::pin!(requests, responses);
        tokio::select! {
            result = &mut responses => log_end("response", result),
            result = &mut requests => {
                let failed = result.is_err();
                log_end("request", result);
                if !failed {
                    log_end("response", responses.await);
                }
            }
        }
    }
}

impl<U: Upstream> Relay<U> {
    /// While the engine is stopped, a ping gets dockerd's last answer instead of starting it,
    /// so IDEs that poll `/_ping` neither start the engine nor keep it running (#36). The next
    /// real request on the connection starts the engine.
    fn answer_ping(&self, head: &[u8]) -> Option<Vec<u8>> {
        if self.upstream.availability() != Availability::OnDemand {
            return None;
        }
        let request = http::parse_request(head).ok()?;
        if !is_ping(&request.method, &request.target) || request.framing().ok()? != Framing::Empty {
            return None;
        }
        self.pings.answer(request.is_head())
    }
}

fn log_end(side: &str, result: Result<(), HttpError>) {
    if let Err(e) = result {
        debug!(side, error = %e, "relay connection ended");
    }
}

async fn forward_requests<C: AsyncRead + Send>(
    first: (Vec<u8>, Tracked),
    mut client: ClientReader<C>,
    mut upstream: WriteHalf<EngineStream>,
    rewriter: Arc<dyn RequestRewriter>,
    exchanges: mpsc::Sender<Exchange>,
    activity: Arc<Activity>,
) -> Result<(), HttpError> {
    let (mut head, request) = first;
    let mut first_request = Some(request);
    loop {
        let request = match first_request.take() {
            Some(request) => request,
            None => activity.enter(request_kind(&head)).await,
        };
        let (verdict, mut answer) = oneshot::channel();
        match prepare(&head, &mut client, rewriter.as_ref()).await {
            Prepared::Local { response, close } => {
                let _ = exchanges
                    .send(Exchange::Local {
                        response,
                        close,
                        verdict,
                    })
                    .await;
            }
            Prepared::Buffered { head, body } => {
                send_forwarded(&exchanges, &head, verdict).await?;
                upstream.write_all(&head).await?;
                upstream.write_all(&body).await?;
            }
            Prepared::Streamed { framing } => {
                send_forwarded(&exchanges, &head, verdict).await?;
                upstream.write_all(&head).await?;
                http::copy_body(framing, &mut client, &mut upstream).await?;
            }
        }
        upstream.flush().await?;
        let verdict = tokio::select! {
            verdict = &mut answer => verdict.unwrap_or(Verdict::Close),
            gone = connection_closed(&mut client) => {
                gone?;
                return Err(HttpError::UnexpectedEof);
            }
        };
        drop(request);
        match verdict {
            Verdict::Next => {}
            Verdict::Close => return Ok(()),
            Verdict::Raw => {
                tokio::io::copy_buf(&mut client, &mut upstream).await?;
                upstream.shutdown().await?;
                return Ok(());
            }
        }
        head = match http::read_head(&mut client).await? {
            Some(head) => head,
            None => {
                upstream.shutdown().await?;
                return Ok(());
            }
        };
    }
}

async fn send_forwarded(
    exchanges: &mpsc::Sender<Exchange>,
    head: &[u8],
    verdict: oneshot::Sender<Verdict>,
) -> Result<(), HttpError> {
    let head_request = head.starts_with(b"HEAD ");
    exchanges
        .send(Exchange::Forwarded {
            head_request,
            kind: request_kind(head),
            verdict,
        })
        .await
        .map_err(|_| HttpError::UnexpectedEof)
}

enum Prepared {
    Local { response: Vec<u8>, close: bool },
    Buffered { head: Vec<u8>, body: Vec<u8> },
    Streamed { framing: Framing },
}

async fn prepare<C: AsyncRead>(
    head: &[u8],
    client: &mut ClientReader<C>,
    rewriter: &dyn RequestRewriter,
) -> Prepared {
    let request = match http::parse_request(head) {
        Ok(request) => request,
        Err(e) => {
            return Prepared::Local {
                response: docker_error(400, &e.to_string(), true),
                close: true,
            };
        }
    };
    let framing = match request.framing() {
        Ok(framing) => framing,
        Err(e) => {
            return Prepared::Local {
                response: docker_error(400, &e.to_string(), true),
                close: true,
            };
        }
    };
    let Some(route) =
        ApiRoute::parse(&request.method, &request.target).filter(|route| rewriter.handles(*route))
    else {
        return Prepared::Streamed { framing };
    };
    let body = match http::read_body(framing, client, MAX_REWRITE_BODY).await {
        Ok(body) => body,
        Err(e @ HttpError::BodyTooLarge { .. }) => {
            return Prepared::Local {
                response: docker_error(413, &e.to_string(), true),
                close: true,
            };
        }
        Err(e) => {
            return Prepared::Local {
                response: docker_error(400, &e.to_string(), true),
                close: true,
            };
        }
    };
    match rewrite_body(rewriter, route, &body) {
        Ok(BodyRewrite::Unchanged) => Prepared::Buffered {
            head: http::with_content_length(head, body.len()),
            body,
        },
        Ok(BodyRewrite::Replaced(body)) => Prepared::Buffered {
            head: http::with_content_length(head, body.len()),
            body,
        },
        Err(e) => {
            debug!(error = %e, route = ?route, "refused a request the engine cannot run");
            Prepared::Local {
                response: http::json_response(
                    e.status(),
                    &serde_json::to_string(&e.docker_error())
                        .unwrap_or_else(|_| r#"{"message":"invalid request"}"#.to_owned()),
                    false,
                ),
                close: false,
            }
        }
    }
}

async fn forward_responses<C: AsyncWrite + Send>(
    mut exchanges: mpsc::Receiver<Exchange>,
    mut upstream: UpstreamReader,
    mut client: WriteHalf<C>,
    activity: Arc<Activity>,
    pings: Arc<PingCache>,
) -> Result<(), HttpError> {
    loop {
        let exchange = tokio::select! {
            biased;
            exchange = exchanges.recv() => match exchange {
                Some(exchange) => exchange,
                None => return Ok(()),
            },
            closed = connection_closed(&mut upstream) => return closed,
        };
        let (head_request, kind, verdict) = match exchange {
            Exchange::Local {
                response,
                close,
                verdict,
            } => {
                client.write_all(&response).await?;
                client.flush().await?;
                let next = if close { Verdict::Close } else { Verdict::Next };
                let _ = verdict.send(next);
                if close {
                    return Ok(());
                }
                continue;
            }
            Exchange::Forwarded {
                head_request,
                kind,
                verdict,
            } => (head_request, kind, verdict),
        };
        let response = loop {
            let Some(raw) = http::read_head(&mut upstream).await? else {
                let _ = verdict.send(Verdict::Close);
                return Ok(());
            };
            client.write_all(&raw).await?;
            let response = http::parse_response(&raw)?;
            if !response.is_interim() {
                break response;
            }
        };
        if kind == RequestKind::Probe {
            pings.remember(&response);
        }
        let framing = if response.is_switching_protocols() {
            Framing::UntilClose
        } else {
            response.framing(head_request)?
        };
        if framing == Framing::UntilClose {
            client.flush().await?;
            let _ = verdict.send(Verdict::Raw);
            let _stream = match kind {
                RequestKind::Observer => None,
                RequestKind::Heavy => Some(activity.heavy_stream()),
                RequestKind::Usage | RequestKind::Probe => Some(activity.stream()),
            };
            tokio::io::copy_buf(&mut upstream, &mut client).await?;
            client.flush().await?;
            return Ok(());
        }
        http::copy_body(framing, &mut upstream, &mut client).await?;
        client.flush().await?;
        let _ = verdict.send(Verdict::Next);
    }
}

/// Resolves when the peer closes the connection; data it sends early stays buffered. On the
/// upstream side between requests, it closes the client too instead of leaving it a dead
/// upstream. On the client side during a response, it ends a stream such as `events` that
/// would otherwise notice the client only at its next write.
async fn connection_closed<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Result<(), HttpError> {
    if reader.fill_buf().await?.is_empty() {
        return Ok(());
    }
    std::future::pending().await
}

#[cfg(test)]
mod tests;
