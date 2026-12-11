use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::{sync::watch, time::Instant};

/// Counts what keeps the engine busy, for idle shutdown (#36, #37).
#[derive(Debug)]
pub struct Activity {
    usage: Mutex<Usage>,
    quiesced: watch::Sender<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Requests whose response has not ended, including `logs -f` and `events`.
    pub requests: usize,
    /// Hijacked or close-delimited streams: attach, exec, BuildKit sessions.
    pub streams: usize,
    /// The last time a request other than a ping started or ended.
    pub last: Instant,
    /// Pulls, builds, loads and prunes in flight, including BuildKit sessions.
    pub heavy: usize,
    /// When the last of those ended. Memory reclaim waits for them (#39).
    pub last_heavy: Option<Instant>,
}

/// Whether a request is real usage or a health probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Usage,
    /// Usage that fills the page cache: pulls, builds, image loads and saves, prunes.
    Heavy,
    /// `/_ping`: counted while in flight, but it does not keep an idle engine running.
    Probe,
    /// `GET /events`: passive watchers such as the GUI or IDE plugins hold it open for good. It
    /// neither counts as in flight nor as recent activity, so the idle stop ends it.
    Observer,
}

impl RequestKind {
    fn is_usage(self) -> bool {
        matches!(self, Self::Usage | Self::Heavy)
    }
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            usage: Mutex::new(Usage {
                requests: 0,
                streams: 0,
                last: Instant::now(),
                heavy: 0,
                last_heavy: None,
            }),
            quiesced: watch::Sender::new(false),
        }
    }
}

impl Activity {
    fn lock(&self) -> MutexGuard<'_, Usage> {
        self.usage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn usage(&self) -> Usage {
        *self.lock()
    }

    /// Starts a request. While an idle stop is in progress, it waits for the stop to end, so a
    /// request either prevents the stop or reaches the engine after it.
    pub async fn enter(self: &Arc<Self>, kind: RequestKind) -> Tracked {
        loop {
            let mut waiting = self.quiesced.subscribe();
            if let Some(tracked) = self.try_enter(kind) {
                return tracked;
            }
            let _ = waiting.wait_for(|quiesced| !quiesced).await;
        }
    }

    /// Starts a request unless an idle stop is in progress.
    pub fn try_enter(self: &Arc<Self>, kind: RequestKind) -> Option<Tracked> {
        let mut usage = self.lock();
        if *self.quiesced.borrow() {
            return None;
        }
        let counter = if kind == RequestKind::Observer {
            Counter::Uncounted
        } else {
            usage.requests += 1;
            Counter::Requests
        };
        if kind.is_usage() {
            usage.last = Instant::now();
        }
        if kind == RequestKind::Heavy {
            usage.heavy += 1;
        }
        Some(Tracked {
            activity: self.clone(),
            counter,
            kind,
        })
    }

    /// Waits until no idle stop is in progress, without starting a request.
    pub async fn settled(&self) {
        let _ = self
            .quiesced
            .subscribe()
            .wait_for(|quiesced| !quiesced)
            .await;
    }

    /// A stream opened by a request that is already tracked.
    pub fn stream(self: &Arc<Self>) -> Tracked {
        self.stream_of(RequestKind::Usage)
    }

    /// A stream such as a BuildKit session, opened by a `Heavy` request.
    pub fn heavy_stream(self: &Arc<Self>) -> Tracked {
        self.stream_of(RequestKind::Heavy)
    }

    fn stream_of(self: &Arc<Self>, kind: RequestKind) -> Tracked {
        let mut usage = self.lock();
        usage.streams += 1;
        usage.last = Instant::now();
        if kind == RequestKind::Heavy {
            usage.heavy += 1;
        }
        Tracked {
            activity: self.clone(),
            counter: Counter::Streams,
            kind,
        }
    }

    /// Holds new requests back when nothing is in flight and nothing happened for `idle`.
    /// Requests wait until the returned guard is dropped.
    pub fn quiesce(self: &Arc<Self>, idle: Duration) -> Option<Quiesced> {
        let usage = self.lock();
        let quiet = !*self.quiesced.borrow()
            && usage.requests == 0
            && usage.streams == 0
            && Instant::now().saturating_duration_since(usage.last) >= idle;
        if !quiet {
            return None;
        }
        self.quiesced.send_replace(true);
        Some(Quiesced {
            activity: self.clone(),
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum Counter {
    Requests,
    Streams,
    Uncounted,
}

#[derive(Debug)]
pub struct Tracked {
    activity: Arc<Activity>,
    counter: Counter,
    kind: RequestKind,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let mut usage = self.activity.lock();
        match self.counter {
            Counter::Requests => usage.requests = usage.requests.saturating_sub(1),
            Counter::Streams => usage.streams = usage.streams.saturating_sub(1),
            Counter::Uncounted => {}
        }
        if self.kind.is_usage() {
            usage.last = Instant::now();
        }
        if self.kind == RequestKind::Heavy {
            usage.heavy = usage.heavy.saturating_sub(1);
            usage.last_heavy = Some(usage.last);
        }
    }
}

/// Requests wait while this is alive.
#[derive(Debug)]
pub struct Quiesced {
    activity: Arc<Activity>,
}

impl Drop for Quiesced {
    fn drop(&mut self) {
        let _usage = self.activity.lock();
        self.activity.quiesced.send_replace(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn pings_do_not_count_as_recent_activity() {
        let activity = Arc::new(Activity::default());
        let idle = Duration::from_secs(10);
        tokio::time::advance(idle).await;
        let ping = activity.enter(RequestKind::Probe).await;
        assert!(activity.quiesce(idle).is_none(), "a ping is in flight");
        drop(ping);
        assert!(activity.quiesce(idle).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_event_stream_does_not_keep_the_engine_running() {
        let activity = Arc::new(Activity::default());
        let idle = Duration::from_secs(10);
        tokio::time::advance(idle).await;
        let events = activity.enter(RequestKind::Observer).await;
        assert_eq!(activity.usage().requests, 0);
        let stop = activity.quiesce(idle);
        assert!(stop.is_some(), "an observer must not block the idle stop");
        drop(stop);
        drop(events);
        assert_eq!(activity.usage().requests, 0);
        assert!(
            activity.quiesce(idle).is_some(),
            "an observer must not count as recent activity",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn requests_reset_the_idle_period() {
        let activity = Arc::new(Activity::default());
        let idle = Duration::from_secs(10);
        tokio::time::advance(idle).await;
        drop(activity.enter(RequestKind::Usage).await);
        assert!(activity.quiesce(idle).is_none());
        tokio::time::advance(idle).await;
        assert!(activity.quiesce(idle).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn streams_block_quiescing() {
        let activity = Arc::new(Activity::default());
        let stream = activity.stream();
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert!(activity.quiesce(Duration::from_secs(1)).is_none());
        drop(stream);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(activity.quiesce(Duration::from_secs(1)).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn heavy_requests_and_streams_are_counted_until_they_end() {
        let activity = Arc::new(Activity::default());
        let pull = activity.enter(RequestKind::Heavy).await;
        let session = activity.heavy_stream();
        let usage = activity.usage();
        assert_eq!((usage.heavy, usage.requests, usage.streams), (2, 1, 1));
        assert_eq!(usage.last_heavy, None);
        tokio::time::advance(Duration::from_secs(5)).await;
        drop(pull);
        assert_eq!(activity.usage().heavy, 1);
        tokio::time::advance(Duration::from_secs(5)).await;
        drop(session);
        let usage = activity.usage();
        assert_eq!(usage.heavy, 0);
        assert_eq!(usage.last_heavy, Some(usage.last));
        drop(activity.enter(RequestKind::Usage).await);
        assert_eq!(activity.usage().last_heavy, usage.last_heavy);
    }

    #[tokio::test(start_paused = true)]
    async fn requests_wait_while_quiesced() {
        let activity = Arc::new(Activity::default());
        let gate = activity.quiesce(Duration::ZERO).unwrap();
        let entered = tokio::spawn({
            let activity = activity.clone();
            async move { activity.enter(RequestKind::Usage).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!entered.is_finished());
        assert_eq!(activity.usage().requests, 0);
        drop(gate);
        let tracked = entered.await.unwrap();
        assert_eq!(activity.usage().requests, 1);
        drop(tracked);
        assert_eq!(activity.usage().requests, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn try_enter_refuses_while_quiesced() {
        let activity = Arc::new(Activity::default());
        let gate = activity.quiesce(Duration::ZERO).unwrap();
        assert!(activity.try_enter(RequestKind::Usage).is_none());
        let settled = tokio::spawn({
            let activity = activity.clone();
            async move { activity.settled().await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!settled.is_finished());
        drop(gate);
        settled.await.unwrap();
        assert_eq!(
            activity.usage().requests,
            0,
            "settling does not start a request",
        );
        assert!(activity.try_enter(RequestKind::Usage).is_some());
    }
}
