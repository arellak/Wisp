//! A source that stops sending, such as a Docker Desktop whose backend died mid-copy, keeps
//! its stream open forever. The copy loops ask a [`Watchdog`] on every tick instead.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::{Stream, StreamExt};
use tokio::time::Instant;

/// How long a source stream may send nothing before its item fails.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) struct Watchdog {
    limit: Duration,
    bytes: u64,
    since: Instant,
    finished: Arc<AtomicBool>,
}

impl Watchdog {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            bytes: 0,
            since: Instant::now(),
            finished: Arc::new(AtomicBool::new(false)),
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

    pub fn limit(&self) -> Duration {
        self.limit
    }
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
}
