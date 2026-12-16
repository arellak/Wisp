//! The Docker API relay (#26): one upstream connection per client connection, HTTP-aware
//! until a connection is hijacked, then a raw byte pipe in both directions.

mod activity;
pub mod http;
mod origin;
mod ping;
mod upstream;

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf},
    sync::{mpsc, oneshot},
    time::timeout,
};
use tracing::{debug, warn};
use wisp_platform::engine::EngineStream;

use crate::rewrite::{
    ApiRoute, BodyRewrite, ContainerStart, DockerErrorBody, RequestRewriter, is_event_stream,
    is_heavy, is_ping, rewrite_body,
};
use http::{Framing, HttpError};

pub use activity::{Activity, Quiesced, RequestKind, Tracked, Usage};
pub use origin::{Origin, StartCause, StartRecord, identify};
pub use ping::PingCache;
pub use upstream::{EngineUpstream, StartPolicy, UpstreamError};

/// 256 KiB, the copy size that keeps hvsocket near 1 GB/s (ADR-011).
pub const COPY_BUFFER: usize = 256 * 1024;
/// Request bodies the rewriter inspects are buffered up to this size.
pub const MAX_REWRITE_BODY: usize = 16 * 1024 * 1024;

/// How long a container start waits for its gate before it goes to dockerd anyway.
pub const START_HOLD_LIMIT: Duration = Duration::from_secs(2);

pub type StartHold = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Holds a container start until something it needs is ready, such as the file event watches
/// on its bind sources (GH-74).
pub trait StartGate: Send + Sync {
    /// `None` lets the start through at once.
    fn hold(&self, start: &ContainerStart) -> Option<StartHold>;
}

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

    /// [`connect`](Self::connect) for a request that may start the engine.
    fn connect_for(
        &self,
        _cause: &StartCause,
    ) -> impl Future<Output = Result<EngineStream, UpstreamError>> + Send {
        self.connect()
    }

    fn availability(&self) -> Availability {
        Availability::Running
    }

    /// Resolves once dockerd runs, without starting the engine.
    fn running(&self) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }

    /// Connects only while dockerd runs; `None` where `connect` would start the engine.
    fn connect_running(
        &self,
    ) -> impl Future<Output = Result<Option<EngineStream>, UpstreamError>> + Send {
        async move {
            if self.availability() == Availability::Running {
                self.connect().await.map(Some)
            } else {
                Ok(None)
            }
        }
    }
}

#[derive(Debug)]
struct Request {
    raw: Vec<u8>,
    parsed: Result<http::RequestHead, HttpError>,
    kind: RequestKind,
    ping_connection: Option<http::Connection>,
}

impl Request {
    fn parse(raw: Vec<u8>) -> Self {
        let parsed = http::parse_request_with_version(&raw);
        let (kind, ping_connection) = match &parsed {
            Ok((r, version)) if is_ping(&r.method, &r.target) => {
                (RequestKind::Probe, Some(r.connection(version)))
            }
            Ok((r, _)) if is_event_stream(&r.method, &r.target) => (RequestKind::Observer, None),
            Ok((r, _)) if is_heavy(&r.method, &r.target) => (RequestKind::Heavy, None),
            _ => (RequestKind::Usage, None),
        };
        Self {
            parsed: parsed.map(|(head, _)| head),
            raw,
            kind,
            ping_connection,
        }
    }
}

pub struct Relay<U> {
    upstream: U,
    rewriter: Arc<dyn RequestRewriter>,
    wsl_rewriter: Option<Arc<dyn RequestRewriter>>,
    activity: Arc<Activity>,
    pings: Arc<PingCache>,
    gate: Option<Arc<dyn StartGate>>,
}

/// What the response side tells the request side after each response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Next,
    Raw,
    Close,
}

#[derive(Debug)]
enum RequestsEnd {
    Done,
    /// The next request could not use this upstream connection: it closed, or an idle stop
    /// began. It goes to a new connection (GH-81).
    Reconnect(Request),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponsesEnd {
    Done,
    /// dockerd closed the connection between two responses.
    UpstreamClosed,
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
    /// The relay reads a body it rewrites before dockerd sees the request, so it answers the
    /// client's `Expect: 100-continue` itself (GH-200).
    Continue,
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
            wsl_rewriter: None,
            activity: Arc::default(),
            pings: Arc::default(),
            gate: None,
        }
    }

    #[must_use]
    pub fn with_start_gate(mut self, gate: Arc<dyn StartGate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// The rewriter for [`Origin::wsl_client`] connections, in place of the usual one.
    #[must_use]
    pub fn with_wsl_client_rewriter(mut self, rewriter: Arc<dyn RequestRewriter>) -> Self {
        self.wsl_rewriter = Some(rewriter);
        self
    }

    pub fn activity(&self) -> Arc<Activity> {
        self.activity.clone()
    }

    /// Serves one client connection until either side closes it.
    pub async fn serve<C>(&self, client: C)
    where
        C: AsyncRead + AsyncWrite + Send + 'static,
    {
        self.serve_from(client, Origin::default()).await;
    }

    /// [`serve`](Self::serve) for a client whose process is known.
    pub async fn serve_from<C>(&self, client: C, origin: Origin)
    where
        C: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut client_read = BufReader::with_capacity(COPY_BUFFER, client_read);
        let mut head = match http::read_head(&mut client_read).await {
            Ok(Some(head)) => Request::parse(head),
            Ok(None) => return,
            Err(e) => {
                debug!(error = %e, "unreadable first request");
                let _ = client_write
                    .write_all(&docker_error(400, &e.to_string(), true))
                    .await;
                return;
            }
        };
        while let Some(next) = self
            .session(head, origin, &mut client_read, &mut client_write)
            .await
        {
            head = next;
        }
    }

    /// Relays requests over one upstream connection, starting with `head`. Returns the request
    /// that has to go to a new upstream connection, if any.
    async fn session<C>(
        &self,
        mut head: Request,
        origin: Origin,
        client_read: &mut ClientReader<C>,
        client_write: &mut WriteHalf<C>,
    ) -> Option<Request>
    where
        C: AsyncRead + AsyncWrite + Send + 'static,
    {
        loop {
            self.activity.settled().await;
            let Some((answer, connection)) = self.answer_ping(&head) else {
                break;
            };
            if client_write.write_all(&answer).await.is_err() || client_write.flush().await.is_err()
            {
                return None;
            }
            if connection == http::Connection::Close {
                return None;
            }
            head = match http::read_head(client_read).await {
                Ok(Some(head)) => Request::parse(head),
                Ok(None) | Err(_) => return None,
            };
        }
        let (upstream, request) = match self.open(&head, origin, client_read).await {
            Ok(Some(opened)) => opened,
            Ok(None) => return None,
            Err(e) => {
                warn!(error = %e, "cannot reach the engine for a Docker API client");
                let _ = client_write
                    .write_all(&docker_error(e.status(), &e.to_string(), true))
                    .await;
                return None;
            }
        };
        let (upstream_read, upstream_write) = tokio::io::split(upstream);
        let upstream_read = BufReader::with_capacity(COPY_BUFFER, upstream_read);
        let (exchanges, pending) = mpsc::channel(1);
        let requests = forward_requests(
            (head, request),
            client_read,
            upstream_write,
            match (&self.wsl_rewriter, origin.wsl_client) {
                (Some(rewriter), true) => rewriter.clone(),
                _ => self.rewriter.clone(),
            },
            self.gate.clone(),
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
        // The response side goes first, so a request that arrives together with an upstream
        // close is sent over a new connection instead of the closed one.
        let ended = tokio::select! {
            biased;
            result = &mut responses => match result {
                Ok(ResponsesEnd::UpstreamClosed) => requests.await,
                result => {
                    log_end("response", result.map(drop));
                    return None;
                }
            },
            result = &mut requests => {
                if matches!(result, Ok(RequestsEnd::Done)) {
                    log_end("response", responses.await.map(drop));
                }
                result
            }
        };
        match ended {
            Ok(RequestsEnd::Reconnect(next)) => Some(next),
            Ok(RequestsEnd::Done) => None,
            Err(e) => {
                log_end("request", Err(e));
                None
            }
        }
    }
}

impl<U: Upstream> Relay<U> {
    /// Passes the activity gate and connects. An events request does not start a stopped
    /// engine: it waits until something else starts it (GH-84). `None` when the client leaves
    /// while it waits.
    async fn open<C: AsyncRead>(
        &self,
        head: &Request,
        origin: Origin,
        client: &mut ClientReader<C>,
    ) -> Result<Option<(EngineStream, Tracked)>, UpstreamError> {
        let kind = head.kind;
        loop {
            if kind != RequestKind::Observer
                || self.upstream.availability() == Availability::Unavailable
            {
                let request = self.activity.enter(kind).await;
                let cause = StartCause::from_request(origin, head.parsed.as_ref().ok());
                return Ok(Some((self.upstream.connect_for(&cause).await?, request)));
            }
            if self.upstream.availability() == Availability::OnDemand {
                debug!("holding an events request until the engine runs");
            }
            let observe = async {
                self.upstream.running().await;
                self.activity.enter(kind).await
            };
            let request = tokio::select! {
                request = observe => request,
                gone = connection_closed(client) => {
                    if let Err(e) = gone {
                        debug!(error = %e, "a held events client failed");
                    }
                    return Ok(None);
                }
            };
            if let Some(upstream) = self.upstream.connect_running().await? {
                return Ok(Some((upstream, request)));
            }
        }
    }

    /// While the engine is stopped, a ping gets dockerd's last answer instead of starting it,
    /// so IDEs that poll `/_ping` neither start the engine nor keep it running (#36). The next
    /// real request on the connection starts the engine.
    fn answer_ping(&self, head: &Request) -> Option<(Vec<u8>, http::Connection)> {
        let connection = head.ping_connection?;
        if self.upstream.availability() != Availability::OnDemand {
            return None;
        }
        let request = head.parsed.as_ref().ok()?;
        if request.framing().ok()? != Framing::Empty {
            return None;
        }
        let answer = self
            .pings
            .answer_with_connection(request.is_head(), connection)?;
        Some((answer, connection))
    }
}

fn log_end(side: &str, result: Result<(), HttpError>) {
    if let Err(e) = result {
        debug!(side, error = %e, "relay connection ended");
    }
}

async fn forward_requests<C: AsyncRead + Send>(
    first: (Request, Tracked),
    client: &mut ClientReader<C>,
    mut upstream: WriteHalf<EngineStream>,
    rewriter: Arc<dyn RequestRewriter>,
    gate: Option<Arc<dyn StartGate>>,
    exchanges: mpsc::Sender<Exchange>,
    activity: Arc<Activity>,
) -> Result<RequestsEnd, HttpError> {
    let (mut head, mut request) = first;
    loop {
        if let Some(gate) = &gate
            && let Ok(parsed) = &head.parsed
        {
            hold_start(gate.as_ref(), parsed).await;
        }
        let (verdict, mut answer) = oneshot::channel();
        match prepare(&head, client, rewriter.as_ref(), &exchanges).await {
            Prepared::Local { response, close } => {
                let _ = exchanges
                    .send(Exchange::Local {
                        response,
                        close,
                        verdict,
                    })
                    .await;
            }
            Prepared::Buffered {
                head: rewritten,
                body,
            } => {
                send_forwarded(&exchanges, &head, verdict).await?;
                write_buffered(rewritten, &body, &mut upstream).await?;
            }
            Prepared::Streamed { framing } => {
                send_forwarded(&exchanges, &head, verdict).await?;
                forward_message(head.raw, framing, client, &mut upstream).await?;
            }
        }
        upstream.flush().await?;
        let verdict = tokio::select! {
            // A zero-byte message immediately after the 101 is stdin EOF.
            // If both futures are ready, preserve the raw response direction.
            biased;
            verdict = &mut answer => verdict.unwrap_or(Verdict::Close),
            gone = connection_closed(client) => {
                gone?;
                return Err(HttpError::UnexpectedEof);
            }
        };
        drop(request);
        match verdict {
            Verdict::Next => {}
            Verdict::Close => return Ok(RequestsEnd::Done),
            Verdict::Raw => {
                tokio::io::copy_buf(client, &mut upstream).await?;
                upstream.shutdown().await?;
                return Ok(RequestsEnd::Done);
            }
        }
        let more = tokio::select! {
            biased;
            data = client.fill_buf() => !data?.is_empty(),
            () = exchanges.closed() => return Ok(RequestsEnd::Done),
        };
        let next = if more {
            http::read_head(client).await?
        } else {
            None
        };
        let Some(next) = next else {
            upstream.shutdown().await?;
            return Ok(RequestsEnd::Done);
        };
        let next = Request::parse(next);
        if exchanges.is_closed() {
            return Ok(RequestsEnd::Reconnect(next));
        }
        let Some(tracked) = activity.try_enter(next.kind) else {
            return Ok(RequestsEnd::Reconnect(next));
        };
        head = next;
        request = tracked;
    }
}

/// Bound the extra copy when combining a small Docker JSON body with its headers.
const INLINE_BODY: usize = 8 * 1024;

async fn write_buffered<W: AsyncWrite + Unpin>(
    mut head: Vec<u8>,
    body: &[u8],
    writer: &mut W,
) -> Result<(), HttpError> {
    if body.len() <= INLINE_BODY {
        head.extend_from_slice(body);
        writer.write_all(&head).await?;
    } else {
        writer.write_all(&head).await?;
        writer.write_all(body).await?;
    }
    Ok(())
}

async fn forward_message<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    head: Vec<u8>,
    framing: Framing,
    reader: &mut BufReader<R>,
    writer: &mut W,
) -> Result<(), HttpError> {
    // Never wait for more bytes here. The sender may be waiting for 100 Continue.
    let buffered = reader.buffer();
    if let Some(body) = framing.buffered_body(&buffered[..buffered.len().min(INLINE_BODY)]) {
        let len = body.len();
        write_buffered(head, body, writer).await?;
        reader.consume(len);
        return Ok(());
    }
    writer.write_all(&head).await?;
    http::copy_body(framing, reader, writer).await
}

async fn hold_start(gate: &dyn StartGate, head: &http::RequestHead) {
    let Some(start) = ContainerStart::parse(&head.method, &head.target) else {
        return;
    };
    let Some(hold) = gate.hold(&start) else {
        return;
    };
    if timeout(START_HOLD_LIMIT, hold).await.is_err() {
        warn!(
            container = %start.container,
            "starting a container before it is ready, after waiting {} s",
            START_HOLD_LIMIT.as_secs(),
        );
    }
}

async fn send_forwarded(
    exchanges: &mpsc::Sender<Exchange>,
    head: &Request,
    verdict: oneshot::Sender<Verdict>,
) -> Result<(), HttpError> {
    let head_request = head.parsed.as_ref().is_ok_and(http::RequestHead::is_head);
    exchanges
        .send(Exchange::Forwarded {
            head_request,
            kind: head.kind,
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
    head: &Request,
    client: &mut ClientReader<C>,
    rewriter: &dyn RequestRewriter,
    exchanges: &mpsc::Sender<Exchange>,
) -> Prepared {
    let request = match &head.parsed {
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
    if framing != Framing::Empty && request.expects_continue() {
        if let Framing::Length(len) = framing
            && len > MAX_REWRITE_BODY as u64
        {
            let e = HttpError::BodyTooLarge {
                limit: MAX_REWRITE_BODY,
            };
            return Prepared::Local {
                response: docker_error(413, &e.to_string(), true),
                close: true,
            };
        }
        if exchanges.send(Exchange::Continue).await.is_err() {
            return Prepared::Local {
                response: Vec::new(),
                close: true,
            };
        }
    }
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
            head: http::with_content_length(&head.raw, body.len()),
            body,
        },
        Ok(BodyRewrite::Replaced(body)) => Prepared::Buffered {
            head: http::with_content_length(&head.raw, body.len()),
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
    client: &mut WriteHalf<C>,
    activity: Arc<Activity>,
    pings: Arc<PingCache>,
) -> Result<ResponsesEnd, HttpError> {
    loop {
        let exchange = tokio::select! {
            biased;
            exchange = exchanges.recv() => match exchange {
                Some(exchange) => exchange,
                None => return Ok(ResponsesEnd::Done),
            },
            closed = connection_closed(&mut upstream) => {
                closed?;
                return Ok(ResponsesEnd::UpstreamClosed);
            }
        };
        let (head_request, kind, verdict) = match exchange {
            Exchange::Continue => {
                client.write_all(http::CONTINUE).await?;
                client.flush().await?;
                continue;
            }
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
                    return Ok(ResponsesEnd::Done);
                }
                continue;
            }
            Exchange::Forwarded {
                head_request,
                kind,
                verdict,
            } => (head_request, kind, verdict),
        };
        let (raw, response) = loop {
            let Some(raw) = http::read_head(&mut upstream).await? else {
                let _ = verdict.send(Verdict::Close);
                return Ok(ResponsesEnd::Done);
            };
            let response = http::parse_response(&raw)?;
            if !response.is_interim() {
                break (raw, response);
            }
            client.write_all(&raw).await?;
            client.flush().await?;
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
            let _stream = match kind {
                RequestKind::Observer => None,
                RequestKind::Heavy => Some(activity.heavy_stream()),
                RequestKind::Usage | RequestKind::Probe => Some(activity.stream()),
            };
            // Transfer activity ownership and publish the switch before
            // exposing even the first response byte.
            let _ = verdict.send(Verdict::Raw);
            client.write_all(&raw).await?;
            client.flush().await?;
            tokio::io::copy_buf(&mut upstream, client).await?;
            client.flush().await?;
            return Ok(ResponsesEnd::Done);
        }
        forward_message(raw, framing, &mut upstream, client).await?;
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
