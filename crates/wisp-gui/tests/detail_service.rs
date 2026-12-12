#![allow(clippy::unwrap_used)]

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use futures_util::stream;
use serde_json::json;
use tokio::{
    sync::{mpsc, watch},
    task::LocalSet,
    time::sleep,
};
use wisp_gui::{
    services::{
        Sink, Update,
        docker::{
            ApiError, ContainerSignal, DetailCommand, DetailOptions, DetailUpdate, DockerDetail,
            EngineClock, LogQuery, LogSince,
            detail::{ContainerInspect, LogChunk, LogStream, StatsSample, StatsStream},
            detail_service::{self, SignalKind},
        },
    },
    state::{
        logs::{CONTAINER_CAPACITY, LogBuffer, LogEntry, LogSource, ansi::Span, ring::MAX_BYTES},
        timestamp::Timestamp,
    },
};

type Sender<T> = mpsc::UnboundedSender<Result<T, ApiError>>;

#[derive(Default)]
struct World {
    calls: Vec<String>,
    stopped: bool,
    queries: Vec<LogQuery>,
    logs: Vec<Sender<LogChunk>>,
    stats: Vec<Sender<StatsSample>>,
    lag: Duration,
}

#[derive(Clone, Default)]
struct FakeDetail(Rc<RefCell<World>>);

fn channel<T: 'static>(
    senders: &mut Vec<Sender<T>>,
) -> std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<T, ApiError>>>> {
    let (sender, mut receiver) = mpsc::unbounded_channel();
    senders.push(sender);
    Box::pin(stream::poll_fn(move |cx| receiver.poll_recv(cx)))
}

impl FakeDetail {
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut().calls)
    }

    fn open_logs(&self) -> usize {
        self.0
            .borrow()
            .logs
            .iter()
            .filter(|s| !s.is_closed())
            .count()
    }

    fn open_stats(&self) -> usize {
        self.0
            .borrow()
            .stats
            .iter()
            .filter(|s| !s.is_closed())
            .count()
    }

    fn write(&self, text: &str) {
        let world = self.0.borrow();
        world
            .logs
            .last()
            .unwrap()
            .send(Ok(LogChunk {
                source: LogSource::Stdout,
                bytes: text.as_bytes().to_vec(),
            }))
            .unwrap();
    }

    fn end_logs(&self) {
        self.0.borrow_mut().logs.clear();
    }

    fn last_query(&self) -> LogQuery {
        *self.0.borrow().queries.last().unwrap()
    }
}

impl EngineClock for FakeDetail {
    async fn engine_time(&self) -> Result<SystemTime, ApiError> {
        self.0.borrow_mut().calls.push("info".to_owned());
        Ok(SystemTime::now() - self.0.borrow().lag)
    }
}

impl DockerDetail for FakeDetail {
    async fn inspect_container(&self, id: &str) -> Result<ContainerInspect, ApiError> {
        self.0.borrow_mut().calls.push(format!("inspect {id}"));
        let running = !self.0.borrow().stopped;
        Ok(ContainerInspect {
            json: json!({"Id": id, "State": {"Running": running}}),
            env: vec!["A=b".to_owned()],
            mounts: Vec::new(),
            ports: Vec::new(),
        })
    }

    fn logs(&self, id: &str, query: LogQuery) -> LogStream {
        let mut world = self.0.borrow_mut();
        world.calls.push(format!("logs {id}"));
        world.queries.push(query);
        channel(&mut world.logs)
    }

    fn stats(&self, id: &str) -> StatsStream {
        let mut world = self.0.borrow_mut();
        world.calls.push(format!("stats {id}"));
        channel(&mut world.stats)
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<DetailUpdate>>>);

impl Recorder {
    fn sink(&self) -> Sink {
        let updates = self.0.clone();
        Arc::new(move |update| {
            if let Update::Detail(update) = update {
                updates.lock().unwrap().push(update);
            }
        })
    }

    /// Takes the updates, which also acknowledges the log batches among them.
    fn take(&self) -> Vec<DetailUpdate> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    fn lines(updates: &[DetailUpdate]) -> Vec<String> {
        updates
            .iter()
            .filter_map(|u| match u {
                DetailUpdate::Logs { lines, .. } => Some(lines),
                _ => None,
            })
            .flatten()
            .map(|entry| entry.line.text.to_string())
            .collect()
    }
}

struct Harness {
    api: FakeDetail,
    recorder: Recorder,
    commands: mpsc::UnboundedSender<DetailCommand>,
    signals: mpsc::UnboundedSender<ContainerSignal>,
    running: watch::Sender<bool>,
}

impl Harness {
    fn start(local: &LocalSet, running: bool, options: DetailOptions) -> Self {
        let api = FakeDetail::default();
        let recorder = Recorder::default();
        let (commands, command_receiver) = mpsc::unbounded_channel();
        let (signals, signal_receiver) = mpsc::unbounded_channel();
        let (running, watch) = watch::channel(running);
        local.spawn_local(detail_service::run(
            api.clone(),
            options,
            command_receiver,
            signal_receiver,
            watch,
            recorder.sink(),
        ));
        Self {
            api,
            recorder,
            commands,
            signals,
            running,
        }
    }

    async fn send(&self, command: DetailCommand) {
        self.commands.send(command).unwrap();
        sleep(Duration::from_millis(1)).await;
    }

    async fn open(&self, since: LogSince) {
        self.send(DetailCommand::Open {
            session: 1,
            id: "web".to_owned(),
            since,
            stats: false,
        })
        .await;
    }

    async fn signal(&self, kind: SignalKind) {
        self.signals
            .send(ContainerSignal {
                id: "web".to_owned(),
                kind,
            })
            .unwrap();
        sleep(Duration::from_millis(1)).await;
    }
}

fn bytes(entry: &LogEntry) -> usize {
    size_of::<LogEntry>() + entry.line.text.len() + entry.line.spans.len() * size_of::<Span>()
}

fn batch_bytes(updates: &[DetailUpdate]) -> Vec<usize> {
    updates
        .iter()
        .filter_map(|u| match u {
            DetailUpdate::Logs { lines, .. } => Some(lines.iter().map(bytes).sum()),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn every_stream_closes_with_the_view() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true, DetailOptions::default());
            h.open(LogSince::All).await;
            assert_eq!(h.api.calls(), ["inspect web", "logs web"]);
            assert_eq!(
                h.api.last_query(),
                LogQuery {
                    since: None,
                    tail: Some(10_000),
                },
            );
            assert_eq!(h.api.open_logs(), 1);

            h.send(DetailCommand::Stats(true)).await;
            assert_eq!(h.api.calls(), ["stats web"]);
            assert_eq!(h.api.open_stats(), 1);
            h.send(DetailCommand::Stats(false)).await;
            assert_eq!(h.api.open_stats(), 0, "stats stream only while visible");
            h.send(DetailCommand::Stats(true)).await;
            assert_eq!(h.api.open_stats(), 1);

            h.send(DetailCommand::Close).await;
            assert_eq!(h.api.open_logs(), 0);
            assert_eq!(h.api.open_stats(), 0);
            h.api.calls();
            sleep(Duration::from_secs(60)).await;
            assert!(h.api.calls().is_empty());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_stopped_engine_gets_no_calls_and_resumes_when_it_runs() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, false, DetailOptions::default());
            h.open(LogSince::All).await;
            h.send(DetailCommand::Stats(true)).await;
            assert!(h.api.calls().is_empty());
            assert_eq!(
                h.recorder.take(),
                [DetailUpdate::EngineStopped { session: 1 }],
            );

            h.running.send_replace(true);
            sleep(Duration::from_millis(1)).await;
            assert_eq!(h.api.calls(), ["inspect web", "logs web", "stats web"]);
            h.api.write("2026-12-11T10:00:01Z hello\n");
            sleep(Duration::from_millis(100)).await;
            assert_eq!(Recorder::lines(&h.recorder.take()), ["hello"]);

            h.running.send_replace(false);
            sleep(Duration::from_millis(1)).await;
            assert_eq!((h.api.open_logs(), h.api.open_stats()), (0, 0));
            assert_eq!(
                h.recorder.take(),
                [DetailUpdate::EngineStopped { session: 1 }],
            );

            h.running.send_replace(true);
            sleep(Duration::from_millis(1)).await;
            assert_eq!(h.api.calls(), ["inspect web", "logs web", "stats web"]);
            assert_eq!(
                h.api.last_query(),
                LogQuery {
                    since: Some(Timestamp {
                        secs: 1_796_983_201,
                        nanos: 0,
                    }),
                    tail: None,
                },
                "the log resumes after the last line shown",
            );
            h.api
                .write("2026-12-11T10:00:01Z hello\n2026-12-11T10:00:02Z again\n");
            sleep(Duration::from_millis(100)).await;
            assert_eq!(
                Recorder::lines(&h.recorder.take()),
                ["again"],
                "lines shown before are not repeated",
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_restarted_container_resumes_its_log() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true, DetailOptions::default());
            h.open(LogSince::All).await;
            h.api.write("2026-12-11T10:00:01Z one\n");
            h.api.end_logs();
            sleep(Duration::from_millis(100)).await;
            let updates = h.recorder.take();
            assert_eq!(Recorder::lines(&updates), ["one"]);
            assert!(updates.contains(&DetailUpdate::LogsEnded {
                session: 1,
                error: None,
            }));
            h.api.calls();

            h.signals
                .send(ContainerSignal {
                    id: "other".to_owned(),
                    kind: SignalKind::Started,
                })
                .unwrap();
            sleep(Duration::from_millis(1)).await;
            assert!(h.api.calls().is_empty(), "other containers do not matter");

            h.signals
                .send(ContainerSignal {
                    id: "web".to_owned(),
                    kind: SignalKind::Started,
                })
                .unwrap();
            sleep(Duration::from_millis(1)).await;
            assert_eq!(h.api.calls(), ["inspect web", "logs web"]);
            assert_eq!(h.api.open_logs(), 1);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn since_is_measured_on_the_engine_clock() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true, DetailOptions::default());
            h.api.0.borrow_mut().lag = Duration::from_secs(10);
            h.open(LogSince::Last(Duration::from_secs(300))).await;
            let since = h.api.last_query().since.unwrap().to_system();
            let expected = SystemTime::now() - Duration::from_secs(310);
            let skew = since
                .duration_since(expected)
                .unwrap_or_else(|e| e.duration());
            assert!(skew < Duration::from_secs(2), "off by {skew:?}");

            h.send(DetailCommand::Logs {
                session: 2,
                since: LogSince::All,
            })
            .await;
            assert_eq!(h.api.open_logs(), 1, "the old log stream closed");
            assert_eq!(h.api.last_query().since, None);
            h.api.write("x\n");
            sleep(Duration::from_millis(100)).await;
            assert!(matches!(
                h.recorder.take().last(),
                Some(DetailUpdate::Logs { session: 2, .. }),
            ));
            h.signal(SignalKind::Stopped).await;
            assert!(
                h.recorder
                    .take()
                    .iter()
                    .any(|update| matches!(update, DetailUpdate::Inspected { session: 1, .. })),
                "the inspect result keeps the view's session",
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_busy_ui_gets_batches_and_bounded_backlog() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let options = DetailOptions {
                tail: 100,
                ..DetailOptions::default()
            };
            let h = Harness::start(&local, true, options);
            h.open(LogSince::All).await;
            for i in 0..50 {
                h.api.write(&format!("line {i}\n"));
            }
            sleep(Duration::from_millis(60)).await;
            let first = h.recorder.0.lock().unwrap().len();
            for i in 50..1_000 {
                h.api.write(&format!("line {i}\n"));
                if i % 50 == 0 {
                    sleep(Duration::from_millis(20)).await;
                }
            }
            sleep(Duration::from_millis(500)).await;
            let held = h.recorder.0.lock().unwrap().len();
            assert!(
                held <= first + 2,
                "the UI has not applied the earlier batches, so at most two are in flight: \
                 {held}",
            );

            let applied = h.recorder.take();
            drop(applied);
            sleep(Duration::from_millis(100)).await;
            let updates = h.recorder.take();
            let lines = Recorder::lines(&updates);
            assert!(
                lines.len() <= 100,
                "the backlog is cut to the tail: {}",
                lines.len(),
            );
            assert_eq!(lines.last().map(String::as_str), Some("line 999"));
            let dropped: usize = updates
                .iter()
                .map(|u| match u {
                    DetailUpdate::Logs { dropped, .. } => *dropped,
                    _ => 0,
                })
                .sum();
            assert!(dropped > 0);
        })
        .await;
}

/// GH-97 TC-3.
#[tokio::test(start_paused = true)]
async fn the_stats_stream_closes_when_the_container_stops() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true, DetailOptions::default());
            h.open(LogSince::All).await;
            h.send(DetailCommand::Stats(true)).await;
            assert_eq!(h.api.open_stats(), 1);
            h.api.calls();

            h.api.0.borrow_mut().stopped = true;
            h.signal(SignalKind::Stopped).await;
            assert_eq!(h.api.open_stats(), 0, "no zeros from a stopped container");
            assert_eq!(h.api.calls(), ["inspect web"]);

            h.send(DetailCommand::Stats(false)).await;
            h.send(DetailCommand::Stats(true)).await;
            assert_eq!(h.api.open_stats(), 0, "the tab shown again opens no stream");
            h.running.send_replace(false);
            sleep(Duration::from_millis(1)).await;
            h.running.send_replace(true);
            sleep(Duration::from_millis(1)).await;
            assert_eq!(h.api.open_stats(), 0, "nor does the engine coming back");
            h.api.calls();

            h.api.0.borrow_mut().stopped = false;
            h.signal(SignalKind::Started).await;
            assert_eq!(h.api.open_stats(), 1);
            assert_eq!(h.api.calls(), ["inspect web", "logs web", "stats web"]);
        })
        .await;
}

/// GH-97 TC-1: 10,000 rows of a 12 KB line that changes its color at every character, while the
/// UI first stalls and then keeps up. Ring, held-back lines and batches in flight stay small.
#[tokio::test(start_paused = true)]
async fn a_flood_of_colorful_lines_stays_within_the_byte_budget() {
    const BUDGET: usize = 16 << 20;
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true, DetailOptions::default());
            h.open(LogSince::All).await;
            let line = "\u{1b}[31ma\u{1b}[32mb".repeat(1_000);
            let mut ring = LogBuffer::new(CONTAINER_CAPACITY);
            let (mut ring_peak, mut in_flight_peak, mut largest_batch) = (0, 0, 0);
            let mut dropped = 0;
            for chunk in 0..105 {
                if chunk < 100 {
                    let rows: String = (0..100)
                        .map(|i| format!("{} {line}\n", chunk * 100 + i))
                        .collect();
                    h.api.write(&rows);
                }
                sleep(Duration::from_millis(20)).await;
                let held = h.recorder.0.lock().unwrap();
                let batches = batch_bytes(&held);
                in_flight_peak = in_flight_peak.max(batches.iter().sum());
                largest_batch = largest_batch.max(batches.into_iter().max().unwrap_or(0));
                drop(held);
                if chunk >= 50 {
                    for update in h.recorder.take() {
                        if let DetailUpdate::Logs {
                            lines,
                            dropped: lost,
                            ..
                        } = update
                        {
                            dropped += lost;
                            ring.push(lines);
                        }
                    }
                    let measured: usize = (0..ring.len())
                        .map(|row| bytes(ring.get(row).unwrap()))
                        .sum();
                    ring_peak = ring_peak.max(measured);
                }
            }
            assert!(dropped > 0, "the stalled UI lost lines");
            assert!(ring_peak <= MAX_BYTES, "ring: {ring_peak}");
            assert!(
                largest_batch <= DetailOptions::default().pending_bytes,
                "held back: {largest_batch}",
            );
            let total = ring_peak + in_flight_peak + largest_batch;
            assert!(total <= BUDGET, "ring + in flight + held back: {total}");
            let newest = ring.get(ring.len() - 1).unwrap();
            assert!(newest.line.text.starts_with("9999 "));
        })
        .await;
}
