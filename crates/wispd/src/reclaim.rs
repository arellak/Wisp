//! When to give the engine's page cache back to Windows (#39, ADR-012 §3). The agent's `light`
//! reclaim frees unmapped page cache in `/wisp` only; WSL then returns the pages within seconds.
//! `full` also compacts the whole VM, which WSL shares with the user's other distros, so wispd
//! never asks for it there.

use std::time::Duration;

use tokio::time::Instant;
use wisp_core::config::ReclaimMode;
use wisp_engine::relay::Usage;

/// No API activity for this long after a pull or build before reclaiming.
pub const QUIET: Duration = Duration::from_secs(60);
/// At most one reclaim per this period.
pub const MIN_INTERVAL: Duration = Duration::from_secs(60);
/// `aggressive` also reclaims this often while enough cache is reclaimable.
pub const PERIODIC: Duration = Duration::from_secs(5 * 60);
/// `aggressive`'s periodic reclaim needs at least this much reclaimable cache.
pub const PERIODIC_THRESHOLD: u64 = 256 * 1024 * 1024;
/// The agent keeps 32 MiB and skips requests under 32 MiB, so less than this frees nothing.
pub const WORTHWHILE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// The engine started and the API has been quiet since: the cache its start read in.
    AfterStart,
    /// A pull, build, load or prune ended and the API has been quiet since.
    AfterHeavy,
    /// `aggressive`: the cache grew again while containers kept running.
    Periodic,
}

/// What the scheduler sees at each tick.
#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    pub now: Instant,
    pub usage: Usage,
    /// `file` minus `file_mapped` of `/wisp`: cache that reclaim can drop.
    pub reclaimable: u64,
}

#[derive(Debug)]
pub struct ReclaimScheduler {
    last_run: Option<Instant>,
    handled_heavy: Option<Instant>,
    /// When the engine became ready, until its start-up reclaim is decided.
    ready: Option<Instant>,
}

impl ReclaimScheduler {
    /// One scheduler per engine run.
    pub fn new(ready: Instant) -> Self {
        Self {
            last_run: None,
            handled_heavy: None,
            ready: Some(ready),
        }
    }

    /// Decides whether to reclaim now. A `Some` counts as a run for the rate limit.
    pub fn decide(&mut self, mode: ReclaimMode, snapshot: &Snapshot) -> Option<Trigger> {
        if mode == ReclaimMode::Off {
            return None;
        }
        let Snapshot {
            now,
            usage,
            reclaimable,
        } = *snapshot;
        if usage.heavy > 0 || now.saturating_duration_since(usage.last) < QUIET {
            return None;
        }
        if self
            .last_run
            .is_some_and(|at| now.saturating_duration_since(at) < MIN_INTERVAL)
        {
            return None;
        }
        let pending_heavy = usage
            .last_heavy
            .filter(|&at| self.handled_heavy != Some(at));
        let start_due = self
            .ready
            .is_some_and(|at| now.saturating_duration_since(at) >= QUIET);
        let trigger = if pending_heavy.is_some() {
            self.handled_heavy = pending_heavy;
            self.ready = None;
            (reclaimable >= WORTHWHILE).then_some(Trigger::AfterHeavy)
        } else if start_due {
            self.ready = None;
            (reclaimable >= WORTHWHILE).then_some(Trigger::AfterStart)
        } else if mode == ReclaimMode::Aggressive
            && reclaimable >= PERIODIC_THRESHOLD
            && self
                .last_run
                .is_none_or(|at| now.saturating_duration_since(at) >= PERIODIC)
        {
            Some(Trigger::Periodic)
        } else {
            None
        };
        if trigger.is_some() {
            self.last_run = Some(now);
        }
        trigger
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    struct Clock {
        start: Instant,
        usage: Usage,
    }

    impl Clock {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                start,
                usage: Usage {
                    requests: 0,
                    streams: 0,
                    last: start,
                    heavy: 0,
                    last_heavy: None,
                },
            }
        }

        fn at(&self, secs: u64) -> Instant {
            self.start + Duration::from_secs(secs)
        }

        fn heavy_ended(&mut self, secs: u64) {
            self.usage.last = self.at(secs);
            self.usage.last_heavy = Some(self.at(secs));
        }

        fn request(&mut self, secs: u64) {
            self.usage.last = self.at(secs);
        }

        fn snapshot(&self, secs: u64, reclaimable: u64) -> Snapshot {
            Snapshot {
                now: self.at(secs),
                usage: self.usage,
                reclaimable,
            }
        }
    }

    fn run(
        scheduler: &mut ReclaimScheduler,
        mode: ReclaimMode,
        clock: &Clock,
        seconds: impl IntoIterator<Item = u64>,
        reclaimable: u64,
    ) -> Vec<(u64, Trigger)> {
        seconds
            .into_iter()
            .filter_map(|s| {
                scheduler
                    .decide(mode, &clock.snapshot(s, reclaimable))
                    .map(|t| (s, t))
            })
            .collect()
    }

    fn every_10s(from: u64, to: u64) -> impl Iterator<Item = u64> {
        (from..=to).step_by(10)
    }

    #[test]
    fn gentle_reclaims_once_60s_after_a_pull_or_build() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.heavy_ended(100);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(100, 1000),
            800 * MIB,
        );
        assert_eq!(runs, [(160, Trigger::AfterHeavy)]);
    }

    #[test]
    fn gentle_gives_the_start_up_cache_back_once_60s_after_the_start() {
        let clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        let runs = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(0, 3600),
            2048 * MIB,
        );
        assert_eq!(runs, [(60, Trigger::AfterStart)]);
    }

    #[test]
    fn api_activity_after_the_start_postpones_the_start_up_reclaim() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.request(45);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(0, 600),
            300 * MIB,
        );
        assert_eq!(runs, [(110, Trigger::AfterStart)]);
    }

    #[test]
    fn a_pull_after_the_start_replaces_the_start_up_reclaim() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.heavy_ended(30);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(0, 3600),
            800 * MIB,
        );
        assert_eq!(runs, [(90, Trigger::AfterHeavy)]);
    }

    #[test]
    fn the_start_up_reclaim_waits_for_a_pull_in_flight() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.request(20);
        clock.usage.heavy = 1;
        let during = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(20, 600),
            800 * MIB,
        );
        assert!(during.is_empty(), "{during:?}");
        clock.usage.heavy = 0;
        clock.heavy_ended(600);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(600, 3600),
            800 * MIB,
        );
        assert_eq!(runs, [(660, Trigger::AfterHeavy)]);
    }

    #[test]
    fn a_small_start_up_cache_is_left_alone_and_not_retried() {
        let clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        let small = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(0, 100),
            WORTHWHILE - 1,
        );
        assert!(small.is_empty(), "{small:?}");
        let later = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(110, 3600),
            2048 * MIB,
        );
        assert!(later.is_empty(), "{later:?}");
    }

    #[test]
    fn api_activity_postpones_the_reclaim() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.heavy_ended(100);
        assert!(
            run(
                &mut scheduler,
                ReclaimMode::Gentle,
                &clock,
                every_10s(100, 150),
                800 * MIB
            )
            .is_empty(),
        );
        clock.request(150);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(150, 400),
            800 * MIB,
        );
        assert_eq!(runs, [(210, Trigger::AfterHeavy)]);
    }

    #[test]
    fn never_during_a_pull_or_build() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.heavy_ended(10);
        clock.usage.heavy = 1;
        for mode in [ReclaimMode::Gentle, ReclaimMode::Aggressive] {
            let runs = run(
                &mut scheduler,
                mode,
                &clock,
                every_10s(10, 3600),
                4096 * MIB,
            );
            assert!(runs.is_empty(), "{mode:?}: {runs:?}");
        }
        clock.usage.heavy = 0;
        clock.heavy_ended(3600);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(3600, 3700),
            4096 * MIB,
        );
        assert_eq!(runs, [(3660, Trigger::AfterHeavy)]);
    }

    #[test]
    fn small_caches_are_left_alone() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.heavy_ended(0);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Aggressive,
            &clock,
            every_10s(0, 3600),
            WORTHWHILE - 1,
        );
        assert!(runs.is_empty(), "{runs:?}");
    }

    #[test]
    fn off_never_reclaims() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.heavy_ended(0);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Off,
            &clock,
            every_10s(0, 3600),
            4096 * MIB,
        );
        assert!(runs.is_empty());
    }

    #[test]
    fn aggressive_also_reclaims_every_5_minutes_while_cache_builds_up() {
        let clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        let runs = run(
            &mut scheduler,
            ReclaimMode::Aggressive,
            &clock,
            every_10s(0, 900),
            300 * MIB,
        );
        assert_eq!(
            runs,
            [
                (60, Trigger::AfterStart),
                (360, Trigger::Periodic),
                (660, Trigger::Periodic),
            ],
        );
        let quiet = run(
            &mut scheduler,
            ReclaimMode::Aggressive,
            &clock,
            every_10s(910, 3600),
            PERIODIC_THRESHOLD - 1,
        );
        assert!(quiet.is_empty(), "{quiet:?}");
    }

    #[test]
    fn each_build_gets_its_own_reclaim() {
        let mut clock = Clock::new();
        let mut scheduler = ReclaimScheduler::new(clock.at(0));
        clock.heavy_ended(0);
        assert_eq!(
            scheduler.decide(ReclaimMode::Gentle, &clock.snapshot(60, 800 * MIB)),
            Some(Trigger::AfterHeavy),
        );
        clock.heavy_ended(70);
        let runs = run(
            &mut scheduler,
            ReclaimMode::Gentle,
            &clock,
            every_10s(70, 600),
            800 * MIB,
        );
        assert_eq!(runs, [(130, Trigger::AfterHeavy)]);
    }
}
