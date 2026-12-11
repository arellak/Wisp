//! `apply_daemon` off the control loop (GH-85). `dockerd --validate` can take up to 30 s, and
//! meanwhile the loop must keep forwarding streams, pings, logs and signals. Applies run one
//! at a time in arrival order, each classified against the result of the previous one. A
//! shutdown cancels them, which kills a running `dockerd --validate`, and answers them with
//! `not_ready`.

use std::{sync::Arc, time::Duration};

use tokio::{
    sync::{Mutex, watch},
    task::JoinSet,
};
use wisp_agent_proto::{
    AgentError, AgentErrorCode, AgentMessage, ApplyMode, DaemonChange, DaemonSettings, Reply,
    RequestId,
};

use crate::{
    carrier::Outbox,
    daemon_file::{DaemonFile, Validator},
    log::Logger,
};

const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Makes a running dockerd read `daemon.json` again.
pub trait Reloader {
    fn reload(&self) -> Result<(), AgentError>;
}

pub struct DaemonApplier<V, R> {
    shared: Arc<Shared<V, R>>,
    outbox: Outbox,
    logger: Logger,
    tasks: JoinSet<()>,
    cancel: watch::Sender<bool>,
}

struct Shared<V, R> {
    file: Arc<DaemonFile<V>>,
    reloader: R,
    applied: Mutex<DaemonSettings>,
}

impl<V, R> DaemonApplier<V, R>
where
    V: Validator + Send + Sync + 'static,
    R: Reloader + Send + Sync + 'static,
{
    /// `applied` are the settings the live `daemon.json` was installed with.
    pub fn new(
        file: Arc<DaemonFile<V>>,
        applied: DaemonSettings,
        reloader: R,
        outbox: Outbox,
        logger: Logger,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                file,
                reloader,
                applied: Mutex::new(applied),
            }),
            outbox,
            logger,
            tasks: JoinSet::new(),
            cancel: watch::Sender::new(false),
        }
    }

    /// Starts the apply and returns at once; the response follows on the outbox.
    pub fn spawn(&mut self, id: RequestId, settings: DaemonSettings) {
        while self.tasks.try_join_next().is_some() {}
        let shared = Arc::clone(&self.shared);
        let outbox = self.outbox.clone();
        let logger = self.logger.clone();
        let mut cancel = self.cancel.subscribe();
        self.tasks.spawn(async move {
            let result = tokio::select! {
                result = shared.apply(settings, &logger) => result,
                _ = cancel.wait_for(|cancelled| *cancelled) => Err(AgentError::new(
                    AgentErrorCode::NotReady,
                    "the agent is shutting down",
                )),
            };
            let message = AgentMessage::Response {
                id,
                outcome: result.map(Reply::Daemon).into(),
            };
            if let Err(e) = outbox.control(&message).await {
                logger.warn(format!("cannot answer the apply_daemon request: {e}"));
            }
        });
    }

    /// Cancels the applies in flight and waits until they have answered.
    pub async fn shutdown(&mut self) {
        self.cancel.send_replace(true);
        let drained = tokio::time::timeout(CANCEL_GRACE, async {
            while self.tasks.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            self.logger
                .warn("apply_daemon requests did not answer in time; dropped them");
            self.tasks.abort_all();
        }
    }
}

impl<V: Validator, R: Reloader> Shared<V, R> {
    async fn apply(
        &self,
        settings: DaemonSettings,
        logger: &Logger,
    ) -> Result<DaemonChange, AgentError> {
        let mut applied = self.applied.lock().await;
        let change = self.file.apply(&applied, &settings).await?;
        if change.mode == ApplyMode::Reload {
            *applied = settings;
            self.reloader.reload()?;
        }
        logger.info(format!(
            "daemon.json change {:?}: {}",
            change.mode,
            change.changed.join(", "),
        ));
        Ok(change)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use serde_json::{Value, json};
    use tokio::{
        io::duplex,
        sync::mpsc,
        time::{Instant, sleep, timeout},
    };
    use wisp_agent_proto::{Frame, FrameKind, Health, Outcome, Versions};

    use super::*;
    use crate::{
        carrier::{CarrierError, spawn_reader, spawn_writer},
        daemon_file::{FILE_NAME, ValidateError},
    };

    #[derive(Default)]
    struct Counters {
        validations: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        reloads: AtomicUsize,
    }

    struct SlowValidator {
        delay: Duration,
        counters: Arc<Counters>,
    }

    impl Validator for SlowValidator {
        async fn validate(&self, _: &Path) -> Result<(), ValidateError> {
            self.counters.validations.fetch_add(1, Ordering::SeqCst);
            let active = self.counters.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.counters.max_active.fetch_max(active, Ordering::SeqCst);
            sleep(self.delay).await;
            self.counters.active.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct CountingReloader(Arc<Counters>);

    impl Reloader for CountingReloader {
        fn reload(&self) -> Result<(), AgentError> {
            self.0.reloads.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    type Inbox = mpsc::Receiver<Result<Frame, CarrierError>>;

    struct Harness {
        applier: DaemonApplier<SlowValidator, CountingReloader>,
        outbox: Outbox,
        inbox: Inbox,
        counters: Arc<Counters>,
        dir: tempfile::TempDir,
        _logs: mpsc::Receiver<wisp_agent_proto::LogLine>,
    }

    fn harness(delay: Duration) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let counters = Arc::new(Counters::default());
        let file = DaemonFile::new(
            dir.path(),
            SlowValidator {
                delay,
                counters: Arc::clone(&counters),
            },
        );
        let (a, b) = duplex(1 << 20);
        let (outbox, _writer) = spawn_writer(a);
        let inbox = spawn_reader(b);
        let (logger, logs) = Logger::new(false);
        let applier = DaemonApplier::new(
            Arc::new(file),
            DaemonSettings::default(),
            CountingReloader(Arc::clone(&counters)),
            outbox.clone(),
            logger,
        );
        Harness {
            applier,
            outbox,
            inbox,
            counters,
            dir,
            _logs: logs,
        }
    }

    fn settings(value: Value) -> DaemonSettings {
        serde_json::from_value(value).unwrap()
    }

    async fn next_response(inbox: &mut Inbox) -> (RequestId, Outcome) {
        loop {
            let frame = inbox.recv().await.unwrap().unwrap();
            if frame.kind != FrameKind::Data {
                continue;
            }
            if let AgentMessage::Response { id, outcome } = frame.decode_control().unwrap() {
                return (id, outcome);
            }
        }
    }

    fn change(outcome: Outcome) -> DaemonChange {
        match outcome {
            Outcome::Result(Reply::Daemon(change)) => change,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_validation_does_not_delay_other_replies() {
        let mut h = harness(Duration::from_secs(10));
        let start = Instant::now();
        h.applier.spawn(1, settings(json!({"debug": true})));
        assert!(start.elapsed() < Duration::from_millis(100));
        h.outbox
            .control(&AgentMessage::Response {
                id: 2,
                outcome: Outcome::Result(Reply::Health(Health {
                    containerd: Default::default(),
                    dockerd: Default::default(),
                    versions: Versions::default(),
                })),
            })
            .await
            .unwrap();

        let (id, outcome) = timeout(Duration::from_millis(100), next_response(&mut h.inbox))
            .await
            .expect("the health reply arrives within 100 ms");
        assert_eq!(id, 2);
        assert!(matches!(outcome, Outcome::Result(Reply::Health(_))));
        assert_eq!(h.counters.validations.load(Ordering::SeqCst), 1);

        let (id, outcome) = timeout(Duration::from_secs(30), next_response(&mut h.inbox))
            .await
            .unwrap();
        assert_eq!(id, 1);
        assert_eq!(change(outcome).mode, ApplyMode::Reload);
        assert!(start.elapsed() >= Duration::from_secs(10));
        assert_eq!(h.counters.reloads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn applies_run_one_at_a_time_in_order() {
        let mut h = harness(Duration::from_secs(1));
        h.applier.spawn(1, settings(json!({"debug": true})));
        h.applier
            .spawn(2, settings(json!({"debug": true, "labels": ["a"]})));
        h.applier
            .spawn(3, settings(json!({"debug": false, "labels": ["a"]})));

        let mut changed = Vec::new();
        for expected in 1..=3 {
            let (id, outcome) = next_response(&mut h.inbox).await;
            assert_eq!(id, expected);
            let change = change(outcome);
            assert_eq!(change.mode, ApplyMode::Reload);
            changed.push(change.changed);
        }
        assert_eq!(changed, [vec!["debug"], vec!["labels"], vec!["debug"]]);
        assert_eq!(h.counters.max_active.load(Ordering::SeqCst), 1);
        assert_eq!(h.counters.reloads.load(Ordering::SeqCst), 3);
        let live: Value =
            serde_json::from_str(&fs::read_to_string(h.dir.path().join(FILE_NAME)).unwrap())
                .unwrap();
        assert_eq!(live["debug"], false);
        assert_eq!(live["labels"], json!(["a"]));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_a_running_validation() {
        let mut h = harness(Duration::from_secs(10));
        h.applier.spawn(1, settings(json!({"debug": true})));
        while h.counters.active.load(Ordering::SeqCst) == 0 {
            sleep(Duration::from_millis(1)).await;
        }
        let start = Instant::now();
        h.applier.shutdown().await;
        assert!(start.elapsed() < Duration::from_secs(1));

        let (id, outcome) = next_response(&mut h.inbox).await;
        assert_eq!(id, 1);
        match outcome {
            Outcome::Error(error) => assert_eq!(error.code, AgentErrorCode::NotReady),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(h.counters.reloads.load(Ordering::SeqCst), 0);
        assert!(files(h.dir.path()).is_empty());
    }
}
