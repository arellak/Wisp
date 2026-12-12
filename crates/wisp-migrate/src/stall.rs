//! A source that stops sending, such as a Docker Desktop whose backend died mid-copy, keeps
//! its stream open forever. The copy loops ask a [`Watchdog`] on every tick instead, and the
//! read-back of a copy waits for each chunk with [`next_within`]. A target that took every
//! byte but never confirms the upload fails the same way after the same limit.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::{Stream, StreamExt};
use tokio::time::Instant;

/// How long a stream may send nothing before its item fails.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) struct Watchdog {
    limit: Duration,
    bytes: u64,
    since: Instant,
    finished: Arc<AtomicBool>,
    finished_at: Option<Instant>,
}

impl Watchdog {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            bytes: 0,
            since: Instant::now(),
            finished: Arc::new(AtomicBool::new(false)),
            finished_at: None,
        }
    }

    /// Ends `stream` with a marker, so the time the target spends after the last byte does
    /// not count as a stall.
    pub fn watch<S: Stream + Send + 'static>(
        &self,
        stream: S,
    ) -> impl Stream<Item = S::Item> + Send + 'static
    where
        S::Item: Send + 'static,
    {
        let finished = Arc::clone(&self.finished);
        stream.chain(
            futures_util::stream::once(async move {
                finished.store(true, Ordering::Relaxed);
            })
            .filter_map(|()| std::future::ready(None)),
        )
    }

    /// Whether the source sent nothing beyond `bytes` for longer than the limit.
    pub fn stalled(&mut self, bytes: u64) -> bool {
        if bytes != self.bytes {
            self.bytes = bytes;
            self.since = Instant::now();
            return false;
        }
        !self.finished.load(Ordering::Relaxed) && self.since.elapsed() >= self.limit
    }

    /// Whether the source finished longer than the limit ago and the target still has not
    /// confirmed what it received.
    pub fn unconfirmed(&mut self) -> bool {
        if !self.finished.load(Ordering::Relaxed) {
            return false;
        }
        self.finished_at.get_or_insert_with(Instant::now).elapsed() >= self.limit
    }

    pub fn limit(&self) -> Duration {
        self.limit
    }
}

/// The stream's next item, or `Err` when it sent nothing for `limit`.
pub(crate) async fn next_within<S: Stream + Unpin>(
    stream: &mut S,
    limit: Duration,
) -> Result<Option<S::Item>, tokio::time::error::Elapsed> {
    tokio::time::timeout(limit, stream.next()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_a_source_without_new_bytes_stalls() {
        let mut watchdog = Watchdog::new(Duration::from_secs(10));
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(!watchdog.stalled(0));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(watchdog.stalled(0));
        assert!(!watchdog.stalled(5));
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(watchdog.stalled(5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_source_never_stalls() {
        let mut watchdog = Watchdog::new(Duration::from_secs(1));
        let stream = watchdog.watch(futures_util::stream::iter([1, 2]));
        assert_eq!(stream.collect::<Vec<_>>().await, [1, 2]);
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(!watchdog.stalled(0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_source_waits_only_the_limit_for_the_confirmation() {
        let mut watchdog = Watchdog::new(Duration::from_secs(10));
        assert!(!watchdog.unconfirmed());
        let stream = watchdog.watch(futures_util::stream::iter([1]));
        stream.collect::<Vec<_>>().await;
        assert!(!watchdog.unconfirmed());
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(!watchdog.unconfirmed());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(watchdog.unconfirmed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_that_stops_after_its_first_chunk_times_out() {
        let limit = Duration::from_secs(1);
        let mut silent = futures_util::stream::pending::<u8>();
        assert!(next_within(&mut silent, limit).await.is_err());
        let mut stopped = futures_util::stream::iter([1]).chain(futures_util::stream::pending());
        assert_eq!(next_within(&mut stopped, limit).await, Ok(Some(1)));
        assert!(next_within(&mut stopped, limit).await.is_err());
        let mut finished = futures_util::stream::iter([1]);
        next_within(&mut finished, limit).await.unwrap();
        assert_eq!(next_within(&mut finished, limit).await, Ok(None));
    }
}
