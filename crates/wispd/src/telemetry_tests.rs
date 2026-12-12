use super::*;
use tokio::{sync::mpsc, task::yield_now, time::advance};

#[test]
fn the_wire_shape_matches_the_receiver_and_excludes_free_text() {
    let v = wsl::VersionReport {
        wsl: wsl::WslVersion::parse("2.7.42.1").unwrap(),
        windows: Some("10.0.26100.1234".into()),
        kernel: Some("private-name".into()),
    };
    let mut report = Report::new(
        Observation {
            start: Start::Unknown,
            elapsed: Duration::from_millis(2000),
            memory: Some(300 * MIB),
            cpu: Some(4.5),
            containers: Some(0),
        },
        Some(&v),
    );
    // Substitute deterministic host buckets and a release shared with the Python fixture.
    report.release = "0.1.0";
    report.arch = "x64";
    report.cores = Some(2);
    report.ram = Some(3);
    report.daemon_memory = Some(1);
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../telemetry/report.json")).unwrap();
    assert_eq!(serde_json::to_value(report).unwrap(), fixture);
    assert_eq!(windows_family("10.0.19045.1"), "10");
    assert_eq!(windows_family("unparseable"), "unknown");
    assert_eq!(wsl_major("new-version"), "other");
    assert_eq!(bucket(33, &[2, 4, 8, 16, 32]), 5);
}

#[test]
fn destination_is_a_fixed_https_route_without_credentials_or_query() {
    assert!(valid_endpoint("https://reports.example.org/v1/reports"));
    for input in [
        "http://reports.example.org/v1/reports",
        "https://someone@reports.example.org/v1/reports",
        "https://reports.example.org/v1/reports?user=a",
        "https://reports.example.org/other",
        "https://reports.example.org/v1/reports#id",
        "",
    ] {
        assert!(!valid_endpoint(input));
    }
}

struct Harness {
    enabled: watch::Sender<bool>,
    states: watch::Sender<EngineState>,
    counts: watch::Sender<Option<usize>>,
    usage: watch::Sender<Option<UsageSample>>,
    reports: mpsc::UnboundedReceiver<Observation>,
    task: JoinHandle<()>,
}

impl Harness {
    fn new(enabled: bool) -> Self {
        let enabled = watch::Sender::new(enabled);
        let states = watch::Sender::new(EngineState::Stopped);
        let counts = watch::Sender::new(None);
        let usage = watch::Sender::new(None);
        let sources = Sources {
            counts: counts.clone(),
            usage: usage.clone(),
        };
        let (send, reports) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(
            enabled.subscribe(),
            states.subscribe(),
            sources,
            || Start::Warm,
            move |sample, token| {
                assert!(permitted(&token));
                send.send(sample).unwrap();
                // Simulate an offline sink that drops each attempt without an acknowledgement.
                std::future::ready(())
            },
        ));
        Self {
            enabled,
            states,
            counts,
            usage,
            reports,
            task,
        }
    }

    async fn start(&self, outcome: EngineState) {
        self.states.send_replace(EngineState::Starting);
        yield_now().await;
        advance(Duration::from_secs(2)).await;
        self.states.send_replace(outcome);
        yield_now().await;
    }

    async fn wait(&self, duration: Duration) {
        advance(duration).await;
        yield_now().await;
        assert!(!self.task.is_finished());
    }
}

#[tokio::test(start_paused = true)]
async fn uses_only_existing_numeric_polls_and_limits_failed_uploads() {
    let mut h = Harness::new(true);
    h.start(EngineState::Running).await;
    h.counts.send(Some(4)).unwrap();
    for i in [1, 2] {
        h.wait(Duration::from_secs(10)).await;
        h.usage
            .send(Some(UsageSample {
                at: Instant::now(),
                cpu_usec: i * 5_000_000,
                memory: i * MIB,
            }))
            .unwrap();
        yield_now().await;
    }
    assert!(h.reports.try_recv().is_err());
    h.wait(OBSERVE).await;
    let report = h.reports.try_recv().unwrap();
    assert_eq!(report.start, Start::Warm);
    assert_eq!(report.elapsed, Duration::from_secs(2));
    assert_eq!(report.memory, Some(2 * MIB));
    assert_eq!(report.cpu, Some(50.0));
    assert_eq!(report.containers, Some(4));
    h.start(EngineState::Running).await;
    h.wait(INTERVAL).await;
    assert!(h.reports.try_recv().is_err());
    h.task.abort();
}

#[tokio::test(start_paused = true)]
async fn opt_out_discards_pending_samples_even_if_reenabled_immediately() {
    let mut h = Harness::new(false);
    h.start(EngineState::Running).await;
    h.wait(OBSERVE).await;
    assert_eq!(h.usage.receiver_count(), 0);
    h.enabled.send_replace(true);
    yield_now().await;
    h.start(EngineState::Running).await;
    assert_eq!(h.usage.receiver_count(), 1);
    let token = h.enabled.subscribe();
    h.enabled.send_replace(false);
    h.enabled.send_replace(true);
    assert!(!permitted(&token));
    h.wait(OBSERVE).await;
    assert!(h.reports.try_recv().is_err());
    h.start(EngineState::Failed {
        code: wisp_core::ErrorCode::EngineFailed,
        message: "private-name".into(),
    })
    .await;
    h.wait(OBSERVE).await;
    let sample = h.reports.try_recv().unwrap();
    assert_eq!(sample.start, Start::Failed);
    assert_eq!(sample.memory, None);
    assert_eq!(sample.containers, None);
    let value = serde_json::to_string(&Report::new(sample, None)).unwrap();
    assert!(!value.contains("private-name"));
    h.task.abort();
}
