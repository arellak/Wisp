use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
    time::Instant,
};
use tracing::{debug, info};
use wisp_core::{
    EngineState,
    state::{ApiClient, LazyStart},
};
use wisp_platform::{
    EngineHost, HostError,
    engine::{EngineStream, TransportError},
};

use super::{
    Availability, StartCause, StartRecord, Upstream,
    origin::{identify, unix_now},
};

/// Whether a client may start the engine (`engine.lazy_start`) and how long it waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartPolicy {
    pub lazy_start: bool,
    /// `engine.start_timeout`.
    pub start_timeout: Duration,
    /// Added when the engine is not installed yet.
    pub install_allowance: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("Wisp engine is stopped. Run `wisp start`.")]
    Stopped,
    #[error("Wisp engine is stopping. Retry after shutdown completes.")]
    Stopping,
    #[error("Wisp engine did not start: {0}")]
    StartFailed(#[source] Arc<HostError>),
    #[error("the Wisp engine start was aborted; see the wispd log")]
    StartAborted,
    #[error(
        "Wisp engine did not start within {}s; see the wispd log (engine.start_timeout)",
        .0.as_secs(),
    )]
    StartTimeout(Duration),
    #[error("cannot reach the Wisp engine: {0}")]
    Transport(#[from] TransportError),
}

impl UpstreamError {
    pub fn status(&self) -> u16 {
        match self {
            Self::Transport(_) => 502,
            Self::Stopped
            | Self::Stopping
            | Self::StartFailed(_)
            | Self::StartAborted
            | Self::StartTimeout(_) => 503,
        }
    }
}

type PolicySource = Arc<dyn Fn() -> StartPolicy + Send + Sync>;
type StartOutcome = Option<Result<(), Arc<HostError>>>;
type StartAttempt = (watch::Receiver<StartOutcome>, Option<Instant>);

/// Connects through the engine's current transport, starting the engine on demand.
pub struct EngineUpstream<H> {
    engine: Arc<H>,
    policy: PolicySource,
    start: Mutex<Option<watch::Receiver<StartOutcome>>>,
    slow_start: watch::Sender<bool>,
    record: Arc<StartRecord>,
}

impl<H: EngineHost> EngineUpstream<H> {
    pub fn new(engine: Arc<H>, policy: impl Fn() -> StartPolicy + Send + Sync + 'static) -> Self {
        Self {
            engine,
            policy: Arc::new(policy),
            start: Mutex::new(None),
            slow_start: watch::Sender::new(false),
            record: Arc::default(),
        }
    }

    /// The client that started the running engine, if one did.
    pub fn starts(&self) -> Arc<StartRecord> {
        self.record.clone()
    }

    /// True while a client-initiated start has been pending for over a second.
    pub fn slow_start(&self) -> watch::Receiver<bool> {
        self.slow_start.subscribe()
    }

    /// Joins the start in progress or begins one, then also returns when it began. The start
    /// runs in its own task, so a client that gives up does not cancel it for the others.
    fn join_start(&self, cause: &StartCause, permit: impl Send + 'static) -> StartAttempt {
        let mut start = self.start.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = start.as_ref().filter(|done| done.borrow().is_none()) {
            return (running.clone(), None);
        }
        let (outcome, done) = watch::channel(None);
        let joining = self.engine.state() == EngineState::Starting;
        if joining {
            debug!("a Docker API client waits for the engine start in progress");
        } else {
            tokio::spawn(attribute(
                cause.clone(),
                done.clone(),
                self.engine.subscribe(),
                self.record.clone(),
            ));
        }
        let engine = self.engine.clone();
        let slow_start = self.slow_start.clone();
        tokio::spawn(async move {
            let _permit = permit;
            // Time the shared start once, even if the first client disconnects.
            let start = engine.start();
            tokio::pin!(start);
            let result = tokio::select! {
                biased;
                result = &mut start => result,
                () = tokio::time::sleep(Duration::from_secs(1)), if !joining => {
                    slow_start.send_replace(true);
                    let result = start.await;
                    slow_start.send_replace(false);
                    result
                }
            };
            outcome.send_replace(Some(result.map_err(Arc::new)));
        });
        *start = Some(done.clone());
        (done, Some(Instant::now()))
    }

    /// Returns when the start began if this call began it.
    async fn start(&self, cause: &StartCause) -> Result<Option<Instant>, UpstreamError> {
        // GH-311: reserve before reading config or spawning. The launch
        // task might first be polled after an explicit stop has returned.
        let permit = self
            .engine
            .lazy_start_permit()
            .ok_or(UpstreamError::Stopping)?;
        let policy = (self.policy)();
        if !policy.lazy_start {
            return Err(UpstreamError::Stopped);
        }
        let deadline = if self.engine.state() == EngineState::NotInstalled {
            policy.start_timeout + policy.install_allowance
        } else {
            policy.start_timeout
        };
        let (mut done, began) = self.join_start(cause, permit);
        match tokio::time::timeout(deadline, done.wait_for(Option::is_some)).await {
            Ok(Ok(outcome)) => match outcome.as_ref() {
                Some(Ok(())) => Ok(began),
                Some(Err(e)) => Err(UpstreamError::StartFailed(e.clone())),
                None => Err(UpstreamError::StartAborted),
            },
            Ok(Err(_)) => Err(UpstreamError::StartAborted),
            Err(_) => Err(UpstreamError::StartTimeout(deadline)),
        }
    }
}

/// Names the client and the request in the log while the engine starts, off the runtime so the
/// start does not wait for it, and keeps them once the engine runs.
async fn attribute(
    cause: StartCause,
    mut done: watch::Receiver<StartOutcome>,
    states: watch::Receiver<EngineState>,
    record: Arc<StartRecord>,
) {
    let at = unix_now();
    let origin = cause.origin;
    let client = match origin.pid {
        Some(pid) => tokio::task::spawn_blocking(move || identify(origin))
            .await
            .unwrap_or_else(|_| ApiClient {
                pid: Some(pid),
                ..ApiClient::default()
            }),
        None => ApiClient::default(),
    };
    let start = LazyStart {
        at,
        client,
        request: cause.request,
    };
    info!("the engine is starting, {start}");
    let started = done
        .wait_for(Option::is_some)
        .await
        .is_ok_and(|outcome| matches!(*outcome, Some(Ok(()))));
    if started {
        record.keep_while_running(start, states).await;
    }
}

impl<H: EngineHost> Upstream for EngineUpstream<H> {
    async fn connect(&self) -> Result<EngineStream, UpstreamError> {
        self.connect_for(&StartCause::default()).await
    }

    async fn connect_for(&self, cause: &StartCause) -> Result<EngineStream, UpstreamError> {
        if let Some(transport) = self.engine.transport() {
            return Ok(transport.connect().await?);
        }
        let began = self.start(cause).await?;
        let transport = self
            .engine
            .transport()
            .ok_or(UpstreamError::Transport(TransportError::Closed))?;
        let stream = transport.connect().await?;
        Ok(match began {
            Some(began) => Box::new(FirstAnswer {
                inner: stream,
                began: Some(began),
            }),
            None => stream,
        })
    }

    fn availability(&self) -> Availability {
        if self.engine.transport().is_some() {
            Availability::Running
        } else if (self.policy)().lazy_start {
            // Passive observers and cached pings stay passive throughout
            // a stop. Only actual demand goes through the start permit.
            Availability::OnDemand
        } else {
            Availability::Unavailable
        }
    }

    async fn running(&self) {
        let mut states = self.engine.subscribe();
        let observable = states
            .wait_for(|state| *state == EngineState::Running && self.engine.transport().is_some())
            .await
            .is_ok();
        if !observable {
            std::future::pending::<()>().await;
        }
    }

    async fn connect_running(&self) -> Result<Option<EngineStream>, UpstreamError> {
        match self.engine.transport() {
            Some(transport) => Ok(Some(transport.connect().await?)),
            None => Ok(None),
        }
    }
}

/// Logs when dockerd's first answer reaches the client whose request started the engine, the
/// end of the start as ADR-009 measures it.
struct FirstAnswer {
    inner: EngineStream,
    began: Option<Instant>,
}

impl AsyncRead for FirstAnswer {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(polled, Poll::Ready(Ok(())))
            && buf.filled().len() > before
            && let Some(began) = self.began.take()
        {
            info!(
                "first Docker API answer {} ms after a client started the engine",
                began.elapsed().as_millis(),
            );
        }
        polled
    }
}

impl AsyncWrite for FirstAnswer {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use wisp_platform::{
        engine::{ConnectFuture, Transport, TransportKind},
        wsl::WslError,
    };

    use super::*;

    struct DuplexTransport;

    impl Transport for DuplexTransport {
        fn kind(&self) -> TransportKind {
            TransportKind::StdioMux
        }

        fn connect(&self) -> ConnectFuture<'_> {
            Box::pin(async {
                let (ours, mut theirs) = duplex(64);
                tokio::spawn(async move {
                    let _ = theirs.write_all(b"pong").await;
                });
                Ok(Box::new(ours) as EngineStream)
            })
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        Up,
        Fast,
        Fail,
        Hang,
    }

    struct SlowEngine {
        state: watch::Sender<EngineState>,
        transport: Mutex<Option<Arc<dyn Transport>>>,
        starts: AtomicUsize,
        outcome: Outcome,
    }

    impl SlowEngine {
        fn new(outcome: Outcome) -> Arc<Self> {
            Arc::new(Self {
                state: watch::Sender::new(EngineState::Stopped),
                transport: Mutex::new(None),
                starts: AtomicUsize::new(0),
                outcome,
            })
        }
    }

    impl EngineHost for SlowEngine {
        fn state(&self) -> EngineState {
            self.state.borrow().clone()
        }

        fn subscribe(&self) -> watch::Receiver<EngineState> {
            self.state.subscribe()
        }

        async fn refresh(&self) -> EngineState {
            self.state()
        }

        async fn start(&self) -> Result<(), HostError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.state.send_replace(EngineState::Starting);
            if self.outcome != Outcome::Fast {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            match self.outcome {
                Outcome::Up | Outcome::Fast => {
                    *self.transport.lock().unwrap() = Some(Arc::new(DuplexTransport));
                    self.state.send_replace(EngineState::Running);
                    Ok(())
                }
                Outcome::Fail => Err(WslError::NotInstalled.into()),
                Outcome::Hang => std::future::pending().await,
            }
        }

        async fn stop(&self) -> Result<(), HostError> {
            Ok(())
        }

        fn transport(&self) -> Option<Arc<dyn Transport>> {
            self.transport.lock().unwrap().clone()
        }
    }

    fn policy(lazy_start: bool) -> StartPolicy {
        StartPolicy {
            lazy_start,
            start_timeout: Duration::from_secs(60),
            install_allowance: Duration::from_secs(120),
        }
    }

    async fn connect_all(
        upstream: &Arc<EngineUpstream<SlowEngine>>,
        count: usize,
    ) -> Vec<Result<EngineStream, UpstreamError>> {
        let clients: Vec<_> = (0..count)
            .map(|_| {
                let upstream = upstream.clone();
                tokio::spawn(async move { upstream.connect().await })
            })
            .collect();
        let mut results = Vec::new();
        for client in clients {
            results.push(client.await.unwrap());
        }
        results
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_during_explicit_stop_cannot_queue_a_restart() {
        let engine = SlowEngine::new(Outcome::Fast);
        let upstream = EngineUpstream::new(engine.clone(), || policy(true));
        engine.state.send_replace(EngineState::Stopping);
        assert_eq!(upstream.availability(), Availability::OnDemand);
        let error = upstream.connect().await.err().unwrap();
        assert_eq!(error.status(), 503);
        assert!(matches!(error, UpstreamError::Stopping));
        assert_eq!(engine.starts.load(Ordering::SeqCst), 0);
        engine.state.send_replace(EngineState::Stopped);
        assert_eq!(upstream.availability(), Availability::OnDemand);
        upstream.connect().await.unwrap();
        assert_eq!(engine.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn one_slow_notice_spans_the_shared_start_even_if_the_first_client_leaves() {
        let engine = SlowEngine::new(Outcome::Up);
        let upstream = EngineUpstream::new(engine.clone(), || policy(true));
        let mut slow = upstream.slow_start();
        drop(upstream.join_start(&cause(), engine.lazy_start_permit().unwrap()));
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(!slow.has_changed().unwrap());
        let (mut done, began) = upstream.join_start(&cause(), engine.lazy_start_permit().unwrap());
        assert!(began.is_none());
        tokio::time::timeout(Duration::from_millis(200), slow.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(*slow.borrow_and_update());
        assert_eq!(engine.state(), EngineState::Starting);
        done.wait_for(Option::is_some).await.unwrap();
        assert!(slow.has_changed().unwrap());
        assert!(!*slow.borrow_and_update());
        assert_eq!(engine.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fast_start_never_announces_itself() {
        let upstream = EngineUpstream::new(SlowEngine::new(Outcome::Fast), || policy(true));
        let slow = upstream.slow_start();
        upstream.connect().await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!slow.has_changed().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_clients_share_one_start() {
        let engine = SlowEngine::new(Outcome::Up);
        let upstream = Arc::new(EngineUpstream::new(engine.clone(), || policy(true)));
        assert_eq!(upstream.availability(), Availability::OnDemand);
        for result in connect_all(&upstream, 20).await {
            let mut stream = result.unwrap();
            let mut pong = [0; 4];
            stream.read_exact(&mut pong).await.unwrap();
            assert_eq!(&pong, b"pong");
        }
        assert_eq!(engine.starts.load(Ordering::SeqCst), 1);
        assert_eq!(upstream.availability(), Availability::Running);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_start_fails_every_waiting_client_once() {
        let engine = SlowEngine::new(Outcome::Fail);
        let upstream = Arc::new(EngineUpstream::new(engine.clone(), || policy(true)));
        for result in connect_all(&upstream, 5).await {
            let err = result.err().unwrap();
            assert_eq!(err.status(), 503);
            assert!(err.to_string().starts_with("Wisp engine did not start: "));
        }
        assert_eq!(engine.starts.load(Ordering::SeqCst), 1);
        assert!(upstream.connect().await.is_err());
        assert_eq!(
            engine.starts.load(Ordering::SeqCst),
            2,
            "a later client tries again",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn clients_give_up_after_the_start_timeout() {
        let engine = SlowEngine::new(Outcome::Hang);
        let upstream = Arc::new(EngineUpstream::new(engine.clone(), || policy(true)));
        let started = tokio::time::Instant::now();
        let err = upstream.connect().await.err().unwrap();
        assert!(matches!(err, UpstreamError::StartTimeout(_)));
        assert_eq!(started.elapsed(), Duration::from_secs(60));
        assert_eq!(err.status(), 503);
    }

    #[tokio::test(start_paused = true)]
    async fn an_install_gets_more_time() {
        let engine = SlowEngine::new(Outcome::Hang);
        engine.state.send_replace(EngineState::NotInstalled);
        let upstream = Arc::new(EngineUpstream::new(engine, || policy(true)));
        let started = tokio::time::Instant::now();
        upstream.connect().await.err().unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(180));
    }

    #[tokio::test(start_paused = true)]
    async fn observers_wait_for_a_start_by_another_client() {
        let engine = SlowEngine::new(Outcome::Up);
        let upstream = Arc::new(EngineUpstream::new(engine.clone(), || policy(true)));
        assert!(upstream.connect_running().await.unwrap().is_none());
        let running = tokio::spawn({
            let upstream = upstream.clone();
            async move { upstream.running().await }
        });
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(!running.is_finished());
        assert_eq!(engine.starts.load(Ordering::SeqCst), 0);
        upstream.connect().await.unwrap();
        running.await.unwrap();
        assert!(upstream.connect_running().await.unwrap().is_some());
        assert_eq!(engine.starts.load(Ordering::SeqCst), 1);
    }

    fn cause() -> StartCause {
        StartCause {
            origin: crate::relay::Origin::default(),
            request: "GET /containers/json".to_owned(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lazy_start_is_kept_while_the_engine_runs() {
        let engine = SlowEngine::new(Outcome::Up);
        let upstream = EngineUpstream::new(engine.clone(), || policy(true));
        upstream.connect_for(&cause()).await.unwrap();
        let mut last = upstream.starts().subscribe();
        let start = last
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(
            start.to_string(),
            "started by unknown client: GET /containers/json",
        );
        upstream.connect_for(&cause()).await.unwrap();
        assert_eq!(upstream.starts().last(), Some(start), "a running engine");
        engine.state.send_replace(EngineState::Stopping);
        last.wait_for(Option::is_none).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn joining_another_start_is_not_a_lazy_start() {
        let engine = SlowEngine::new(Outcome::Up);
        engine.state.send_replace(EngineState::Starting);
        let upstream = EngineUpstream::new(engine.clone(), || policy(true));
        let slow = upstream.slow_start();
        upstream.connect_for(&cause()).await.unwrap();
        assert!(!slow.has_changed().unwrap());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(upstream.starts().last(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_lazy_start_is_not_kept() {
        let engine = SlowEngine::new(Outcome::Fail);
        let upstream = EngineUpstream::new(engine.clone(), || policy(true));
        upstream.connect_for(&cause()).await.err().unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(upstream.starts().last(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn without_lazy_start_a_stopped_engine_stays_stopped() {
        let engine = SlowEngine::new(Outcome::Up);
        let upstream = Arc::new(EngineUpstream::new(engine.clone(), || policy(false)));
        assert_eq!(upstream.availability(), Availability::Unavailable);
        let err = upstream.connect().await.err().unwrap();
        assert!(matches!(err, UpstreamError::Stopped));
        assert_eq!(engine.starts.load(Ordering::SeqCst), 0);
    }
}
