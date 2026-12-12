//! Idle shutdown (#37): stops the engine once nothing runs in it and no client has used it for
//! `engine.idle_timeout`.

use std::{future::Future, sync::Arc, time::Duration};

use tokio::{
    sync::watch,
    time::{Instant, sleep},
};
use tracing::{debug, info, warn};
use wisp_core::{Config, EngineState};
use wisp_engine::relay::{Activity, Usage};
use wisp_platform::EngineHost;

use crate::{
    containers::{ActiveContainers, ContainerError, RestartMemo},
    disk::DiskApi,
};

const MIN_POLL: Duration = Duration::from_secs(1);
const MAX_POLL: Duration = Duration::from_secs(30);
/// Still polled with idle shutdown off, to keep the restart-policy memo current.
const DISABLED_POLL: Duration = Duration::from_secs(60);

/// Lists the containers that keep the engine busy: running, paused or restarting.
pub trait ContainerSource: Send + Sync + 'static {
    fn active(&self) -> impl Future<Output = Result<ActiveContainers, ContainerError>> + Send;
}

pub fn poll_interval(idle_timeout: Duration) -> Duration {
    if idle_timeout.is_zero() {
        return DISABLED_POLL;
    }
    (idle_timeout / 5).clamp(MIN_POLL, MAX_POLL)
}

/// Shared with the tray. A pause is local to this daemon and never changes config.toml.
#[derive(Clone, Default)]
pub struct IdlePause(Arc<std::sync::Mutex<Option<Instant>>>);

impl IdlePause {
    pub fn deadline(&self) -> Option<Instant> {
        let until = *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        until.filter(|end| *end > Instant::now())
    }

    pub fn set(&self, paused: bool) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            paused.then(|| Instant::now() + Duration::from_secs(3600));
    }
}

pub struct IdleMonitor<H, C> {
    engine: Arc<H>,
    activity: Arc<Activity>,
    containers: C,
    config: watch::Receiver<Config>,
    memo: Option<RestartMemo>,
    disk: Option<Arc<dyn DiskApi>>,
    stops: watch::Sender<u64>,
    pause: IdlePause,
}

impl<H: EngineHost, C: ContainerSource> IdleMonitor<H, C> {
    pub fn new(
        engine: Arc<H>,
        activity: Arc<Activity>,
        containers: C,
        config: watch::Receiver<Config>,
        memo: Option<RestartMemo>,
    ) -> Self {
        Self {
            engine,
            activity,
            containers,
            config,
            memo,
            disk: None,
            stops: watch::Sender::new(0),
            pause: IdlePause::default(),
        }
    }

    /// Trims the engine disk before an idle stop, so a sparse VHDX shrinks while nobody waits.
    pub fn trim_before_stop(mut self, disk: Arc<dyn DiskApi>) -> Self {
        self.disk = Some(disk);
        self
    }

    pub fn pause(&self) -> IdlePause {
        self.pause.clone()
    }

    /// Counts the idle stops, for the tray's notification.
    pub fn stops(&self) -> watch::Receiver<u64> {
        self.stops.subscribe()
    }

    pub async fn run(mut self) {
        let mut states = self.engine.subscribe();
        loop {
            if states
                .wait_for(|state| *state == EngineState::Running)
                .await
                .is_err()
            {
                return;
            }
            if !self.watch_running(&mut states).await {
                return;
            }
        }
    }

    fn idle_timeout(&self) -> Duration {
        self.config.borrow().engine.idle_timeout
    }

    async fn active(&self) -> Result<ActiveContainers, ContainerError> {
        let active = self.containers.active().await;
        if let (Ok(active), Some(memo)) = (&active, &self.memo) {
            memo.record(active.with_restart_policy);
        }
        active
    }

    /// Returns `false` once the engine can no longer be observed.
    async fn watch_running(&mut self, states: &mut watch::Receiver<EngineState>) -> bool {
        let mut busy = Instant::now();
        let mut had_containers = false;
        let mut trimmed: Option<Instant> = None;
        loop {
            tokio::select! {
                () = sleep(poll_interval(self.idle_timeout())) => {}
                changed = states.changed() => if changed.is_err() {
                    return false;
                },
                Ok(()) = self.config.changed() => continue,
            }
            if *states.borrow() != EngineState::Running {
                return true;
            }
            match self.active().await {
                Ok(active) if active.total > 0 => {
                    busy = Instant::now();
                    had_containers = true;
                }
                Ok(_) => {
                    if had_containers {
                        busy = Instant::now();
                        had_containers = false;
                    }
                }
                Err(e) => {
                    debug!(error = %e, "cannot list the engine's containers");
                    busy = Instant::now();
                }
            }
            if self.stop_due(busy).is_none() {
                continue;
            }
            let last_use = self.activity.usage().last;
            if trimmed.is_none_or(|at| at < busy.max(last_use)) {
                self.trim().await;
                trimmed = Some(Instant::now());
            }
            let Some(timeout) = self.stop_due(busy) else {
                continue;
            };
            let Some(quiesced) = self.activity.quiesce(timeout) else {
                continue;
            };
            match self.active().await {
                Ok(active) if active.total == 0 => {}
                _ => {
                    busy = Instant::now();
                    continue;
                }
            }
            let Some(timeout) = self.stop_due(busy) else {
                continue;
            };
            info!(
                idle_timeout = ?timeout,
                "no containers and no Docker API use, stopping the idle engine",
            );
            self.stops.send_modify(|stops| *stops += 1);
            if let Err(e) = self.engine.stop().await {
                warn!(error = %e, "the idle engine did not stop cleanly");
            }
            drop(quiesced);
            return true;
        }
    }

    /// The idle timeout when the engine may stop now. Read again after every await, so a
    /// timeout changed or turned off meanwhile applies before the stop (GH-199).
    fn stop_due(&self, busy: Instant) -> Option<Duration> {
        let timeout = self.idle_timeout();
        let due = !timeout.is_zero()
            && busy.elapsed() >= timeout
            && self.pause.deadline().is_none()
            && unused_for(&self.activity.usage(), timeout);
        due.then_some(timeout)
    }

    /// Runs before the activity gate closes, so requests are not held for the trim (GH-91).
    async fn trim(&self) {
        if let Some(disk) = &self.disk
            && let Err(e) = disk.trim().await
        {
            warn!(error = %e, "cannot trim the engine disk before the idle stop");
        }
    }
}

fn unused_for(usage: &Usage, idle: Duration) -> bool {
    usage.requests == 0
        && usage.streams == 0
        && Instant::now().saturating_duration_since(usage.last) >= idle
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use wisp_engine::relay::RequestKind;
    use wisp_platform::{HostError, engine::Transport};

    use super::*;

    struct FakeEngine {
        state: watch::Sender<EngineState>,
        stops: Mutex<Vec<Instant>>,
    }

    impl FakeEngine {
        fn running() -> Arc<Self> {
            Arc::new(Self {
                state: watch::Sender::new(EngineState::Running),
                stops: Mutex::default(),
            })
        }

        fn stops(&self) -> Vec<Instant> {
            self.stops.lock().unwrap().clone()
        }
    }

    impl EngineHost for FakeEngine {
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
            self.state.send_replace(EngineState::Running);
            Ok(())
        }

        async fn stop(&self) -> Result<(), HostError> {
            self.stops.lock().unwrap().push(Instant::now());
            self.state.send_replace(EngineState::Stopped);
            Ok(())
        }

        fn transport(&self) -> Option<Arc<dyn Transport>> {
            None
        }
    }

    /// `None` makes listing fail.
    #[derive(Clone)]
    struct FakeContainers(Arc<Mutex<Option<ActiveContainers>>>);

    impl Default for FakeContainers {
        fn default() -> Self {
            Self(Arc::new(Mutex::new(Some(ActiveContainers::default()))))
        }
    }

    impl FakeContainers {
        fn set(&self, total: usize, with_restart_policy: usize) {
            *self.0.lock().unwrap() = Some(ActiveContainers {
                total,
                with_restart_policy,
            });
        }

        fn fail(&self) {
            *self.0.lock().unwrap() = None;
        }
    }

    impl ContainerSource for FakeContainers {
        async fn active(&self) -> Result<ActiveContainers, ContainerError> {
            self.0.lock().unwrap().ok_or(ContainerError::NotRunning)
        }
    }

    const IDLE: Duration = Duration::from_secs(15);

    struct Harness {
        engine: Arc<FakeEngine>,
        activity: Arc<Activity>,
        containers: FakeContainers,
        config: watch::Sender<Config>,
        idle_stops: watch::Receiver<u64>,
        pause: IdlePause,
        started: Instant,
    }

    fn monitor(idle_timeout: Duration) -> Harness {
        let engine = FakeEngine::running();
        let activity = Arc::new(Activity::default());
        let containers = FakeContainers::default();
        let mut config = Config::default();
        config.engine.idle_timeout = idle_timeout;
        let config = watch::Sender::new(config);
        let idle = IdleMonitor::new(
            engine.clone(),
            activity.clone(),
            containers.clone(),
            config.subscribe(),
            None,
        );
        let pause = idle.pause();
        let idle_stops = idle.stops();
        tokio::spawn(idle.run());
        Harness {
            engine,
            activity,
            containers,
            config,
            idle_stops,
            pause,
            started: Instant::now(),
        }
    }

    fn stopped_after(h: &Harness) -> Vec<Duration> {
        h.engine
            .stops()
            .iter()
            .map(|at| at.duration_since(h.started))
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn pause_expires_after_one_hour_without_overwriting_the_timeout() {
        let h = monitor(Duration::from_secs(300));
        h.pause.set(true);
        sleep(Duration::from_secs(3599)).await;
        assert!(h.engine.stops().is_empty());
        sleep(Duration::from_secs(2)).await;
        assert_eq!(stopped_after(&h), [Duration::from_secs(3600)]);
        assert_eq!(
            h.config.borrow().engine.idle_timeout,
            Duration::from_secs(300),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ending_a_pause_resumes_the_normal_idle_check() {
        let h = monitor(IDLE);
        h.pause.set(true);
        sleep(IDLE + Duration::from_secs(1)).await;
        assert!(h.engine.stops().is_empty());
        h.pause.set(false);
        sleep(Duration::from_secs(3)).await;
        assert_eq!(h.engine.state(), EngineState::Stopped);
    }

    #[test]
    fn the_poll_interval_follows_the_timeout() {
        assert_eq!(
            poll_interval(Duration::from_secs(15)),
            Duration::from_secs(3),
        );
        assert_eq!(poll_interval(Duration::from_secs(300)), MAX_POLL);
        assert_eq!(poll_interval(Duration::from_secs(2)), MIN_POLL);
        assert_eq!(poll_interval(Duration::ZERO), DISABLED_POLL);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unused_engine_stops_after_the_idle_timeout() {
        let h = monitor(IDLE);
        sleep(IDLE - Duration::from_secs(1)).await;
        assert!(h.engine.stops().is_empty());
        assert_eq!(*h.idle_stops.borrow(), 0);
        sleep(Duration::from_secs(5)).await;
        assert_eq!(stopped_after(&h), [IDLE]);
        assert_eq!(h.engine.state(), EngineState::Stopped);
        assert_eq!(
            *h.idle_stops.borrow(),
            1,
            "the tray learns about idle stops",
        );
    }

    struct TrimRecorder {
        engine: Arc<FakeEngine>,
        seen: Mutex<Vec<EngineState>>,
    }

    impl crate::disk::DiskApi for TrimRecorder {
        fn usage(&self) -> crate::disk::DiskFuture<'_, wisp_core::disk::DiskReport> {
            Box::pin(async { Ok(wisp_core::disk::DiskReport::default()) })
        }

        fn trim(&self) -> crate::disk::DiskFuture<'_, wisp_core::disk::TrimResult> {
            Box::pin(async move {
                self.seen.lock().unwrap().push(self.engine.state());
                Ok(wisp_core::disk::TrimResult {
                    discarded_bytes: 0,
                    elapsed_ms: 0,
                    allocated_before: 0,
                    allocated_after: 0,
                })
            })
        }

        fn compact(
            &self,
            _: wisp_core::disk::RunningEngine,
        ) -> crate::disk::DiskFuture<'_, wisp_core::disk::CompactResult> {
            Box::pin(async { unreachable!("the idle monitor never compacts") })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_idle_stop_trims_the_disk_while_the_engine_still_runs() {
        let engine = FakeEngine::running();
        let recorder = Arc::new(TrimRecorder {
            engine: engine.clone(),
            seen: Mutex::default(),
        });
        let mut config = Config::default();
        config.engine.idle_timeout = IDLE;
        let config = watch::Sender::new(config);
        tokio::spawn(
            IdleMonitor::new(
                engine.clone(),
                Arc::new(Activity::default()),
                FakeContainers::default(),
                config.subscribe(),
                None,
            )
            .trim_before_stop(recorder.clone())
            .run(),
        );
        sleep(IDLE + Duration::from_secs(5)).await;
        assert_eq!(engine.state(), EngineState::Stopped);
        assert_eq!(*recorder.seen.lock().unwrap(), [EngineState::Running]);
    }

    const SLOW_TRIM: Duration = Duration::from_secs(30);

    #[derive(Default)]
    struct SlowTrim {
        started: Mutex<Vec<Instant>>,
    }

    impl SlowTrim {
        fn started(&self) -> usize {
            self.started.lock().unwrap().len()
        }
    }

    impl crate::disk::DiskApi for SlowTrim {
        fn usage(&self) -> crate::disk::DiskFuture<'_, wisp_core::disk::DiskReport> {
            Box::pin(async { Ok(wisp_core::disk::DiskReport::default()) })
        }

        fn trim(&self) -> crate::disk::DiskFuture<'_, wisp_core::disk::TrimResult> {
            Box::pin(async move {
                self.started.lock().unwrap().push(Instant::now());
                sleep(SLOW_TRIM).await;
                Ok(wisp_core::disk::TrimResult {
                    discarded_bytes: 0,
                    elapsed_ms: 0,
                    allocated_before: 0,
                    allocated_after: 0,
                })
            })
        }

        fn compact(
            &self,
            _: wisp_core::disk::RunningEngine,
        ) -> crate::disk::DiskFuture<'_, wisp_core::disk::CompactResult> {
            Box::pin(async { unreachable!("the idle monitor never compacts") })
        }
    }

    /// GH-91 TC-1.
    #[tokio::test(start_paused = true)]
    async fn requests_are_not_held_while_the_disk_is_trimmed() {
        let engine = FakeEngine::running();
        let activity = Arc::new(Activity::default());
        let disk = Arc::new(SlowTrim::default());
        let mut config = Config::default();
        config.engine.idle_timeout = IDLE;
        let config = watch::Sender::new(config);
        tokio::spawn(
            IdleMonitor::new(
                engine.clone(),
                activity.clone(),
                FakeContainers::default(),
                config.subscribe(),
                None,
            )
            .trim_before_stop(disk.clone())
            .run(),
        );
        sleep(IDLE + Duration::from_secs(1)).await;
        assert_eq!(disk.started(), 1, "the trim is under way");
        tokio::time::timeout(Duration::from_millis(1), activity.settled())
            .await
            .expect("a ping is answered from the cache during the trim");
        let request = activity
            .try_enter(RequestKind::Usage)
            .expect("a request reaches the engine during the trim");
        sleep(SLOW_TRIM).await;
        assert!(engine.stops().is_empty(), "the request keeps the engine");
        drop(request);
        let ended = Instant::now();
        sleep(IDLE + SLOW_TRIM + Duration::from_secs(10)).await;
        let stops = engine.stops();
        assert_eq!(stops.len(), 1);
        assert!(stops[0].duration_since(ended) >= IDLE);
        assert_eq!(
            disk.started(),
            2,
            "the use since the first trim is trimmed too",
        );
    }

    /// GH-199: the timeout changes while the disk is trimmed before the idle stop.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_changed_during_the_trim_applies_before_the_stop() {
        for changed in [Duration::ZERO, IDLE * 10] {
            let engine = FakeEngine::running();
            let disk = Arc::new(SlowTrim::default());
            let mut config = Config::default();
            config.engine.idle_timeout = IDLE;
            let config = watch::Sender::new(config);
            let idle = IdleMonitor::new(
                engine.clone(),
                Arc::new(Activity::default()),
                FakeContainers::default(),
                config.subscribe(),
                None,
            )
            .trim_before_stop(disk.clone());
            let idle_stops = idle.stops();
            let started = Instant::now();
            let task = tokio::spawn(idle.run());
            sleep(IDLE + Duration::from_secs(1)).await;
            assert_eq!(disk.started(), 1, "the trim is under way");
            config.send_modify(|c| c.engine.idle_timeout = changed);
            sleep(SLOW_TRIM + Duration::from_secs(10)).await;
            assert!(engine.stops().is_empty(), "{changed:?}");
            assert_eq!(*idle_stops.borrow(), 0, "{changed:?}");
            if changed.is_zero() {
                sleep(Duration::from_secs(3600)).await;
                assert!(engine.stops().is_empty(), "idle shutdown is off");
            } else {
                sleep(changed).await;
                let stops = engine.stops();
                assert_eq!(stops.len(), 1);
                assert!(stops[0].duration_since(started) >= changed, "{stops:?}");
                assert_eq!(*idle_stops.borrow(), 1);
            }
            task.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn running_containers_keep_the_engine_and_the_timeout_counts_from_their_end() {
        let h = monitor(IDLE);
        h.containers.set(1, 0);
        sleep(Duration::from_secs(60)).await;
        assert!(h.engine.stops().is_empty(), "a running container");
        h.containers.set(0, 0);
        sleep(Duration::from_secs(60)).await;
        let stopped = stopped_after(&h);
        assert_eq!(stopped.len(), 1);
        assert!(
            stopped[0] >= Duration::from_secs(60) + IDLE,
            "the timeout starts when the container is gone: {stopped:?}",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_request_keeps_the_engine_running() {
        let h = monitor(IDLE);
        let logs = h.activity.enter(RequestKind::Usage).await;
        sleep(Duration::from_secs(120)).await;
        assert!(h.engine.stops().is_empty(), "docker logs -f is still open");
        drop(logs);
        let ended = Instant::now();
        sleep(Duration::from_secs(60)).await;
        let stops = h.engine.stops();
        assert_eq!(stops.len(), 1);
        assert!(stops[0].duration_since(ended) >= IDLE);
    }

    #[tokio::test(start_paused = true)]
    async fn hijacked_streams_keep_the_engine_running() {
        let h = monitor(IDLE);
        let attach = h.activity.stream();
        sleep(Duration::from_secs(120)).await;
        assert!(h.engine.stops().is_empty());
        drop(attach);
        sleep(Duration::from_secs(60)).await;
        assert_eq!(h.engine.stops().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn polling_pings_do_not_keep_the_engine_running() {
        let h = monitor(IDLE);
        for _ in 0..20 {
            drop(h.activity.enter(RequestKind::Probe).await);
            sleep(Duration::from_secs(2)).await;
        }
        assert_eq!(stopped_after(&h).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn api_use_restarts_the_idle_period() {
        let h = monitor(IDLE);
        sleep(Duration::from_secs(10)).await;
        drop(h.activity.enter(RequestKind::Usage).await);
        sleep(Duration::from_secs(10)).await;
        assert!(h.engine.stops().is_empty());
        sleep(Duration::from_secs(10)).await;
        assert_eq!(h.engine.stops().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_disables_idle_shutdown_and_a_new_timeout_applies_live() {
        let h = monitor(Duration::ZERO);
        sleep(Duration::from_secs(3600)).await;
        assert!(h.engine.stops().is_empty());
        h.config.send_modify(|c| c.engine.idle_timeout = IDLE);
        sleep(IDLE + Duration::from_secs(5)).await;
        assert_eq!(h.engine.stops().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_engine_whose_containers_cannot_be_listed_is_not_stopped() {
        let h = monitor(IDLE);
        h.containers.fail();
        sleep(Duration::from_secs(300)).await;
        assert!(h.engine.stops().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_restarted_engine_is_watched_again() {
        let h = monitor(IDLE);
        sleep(IDLE + Duration::from_secs(5)).await;
        assert_eq!(h.engine.stops().len(), 1);
        sleep(Duration::from_secs(600)).await;
        assert_eq!(h.engine.stops().len(), 1, "a stopped engine is left alone");
        h.engine.start().await.unwrap();
        sleep(IDLE + Duration::from_secs(5)).await;
        assert_eq!(h.engine.stops().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_during_the_stop_waits_for_it() {
        let h = monitor(IDLE);
        sleep(IDLE - Duration::from_millis(1)).await;
        let quiesced = h.activity.quiesce(Duration::ZERO).unwrap();
        let waiting = tokio::spawn({
            let activity = h.activity.clone();
            async move { activity.enter(RequestKind::Usage).await }
        });
        sleep(Duration::from_secs(1)).await;
        assert!(!waiting.is_finished());
        drop(quiesced);
        drop(waiting.await.unwrap());
        sleep(Duration::from_secs(5)).await;
        assert!(
            h.engine.stops().is_empty(),
            "the request restarted the idle period",
        );
    }
}
