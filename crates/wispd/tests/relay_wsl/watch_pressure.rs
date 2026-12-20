//! GH-311: use Windows directories with a fan-out like a sharded object store.
//! Keep the standard daemon, Compose, runc and the real host watcher in the loop.

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use tokio::time::{sleep, timeout, timeout_at};
use wisp_core::{EngineState, metrics::EngineUsage};
use wisp_ipc::{Client, Event, Subscription, Topic};

use super::{Docker, wait};

const PROJECT: &str = r#"services:
  storage:
    image: alpine
    pull_policy: never
    command: ["sh", "-c", "trap 'exit 0' TERM; while :; do sleep 0.1; done"]
    volumes: [./data:/data, ./meta:/meta, ./config:/config]
  web:
    image: alpine
    pull_policy: never
    command: ["sh", "-c", "trap 'exit 0' TERM; while :; do sleep 0.1; done"]
    volumes: [./src:/src, ./assets:/assets]
"#;

fn project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    for path in ["src/lib", "config", "assets", "meta", "data"] {
        fs::create_dir_all(project.path().join(path)).unwrap();
    }
    // Exceed even the 20,000-pin ceiling if WSL grants more than 10,240 fds.
    for bucket in 0..256 {
        let parent = project.path().join(format!("data/{bucket:02x}"));
        fs::create_dir(&parent).unwrap();
        for shard in 0..80 {
            fs::create_dir(parent.join(shard.to_string())).unwrap();
        }
    }
    fs::write(project.path().join("compose.yaml"), PROJECT).unwrap();
    project
}

fn command(docker: &Docker, args: &[&str], seconds: u64) -> String {
    let result =
        tokio::task::block_in_place(|| wait(docker.command(args), Duration::from_secs(seconds)));
    assert!(
        result.status.success(),
        "docker {args:?} failed: {}",
        String::from_utf8_lossy(&result.stderr),
    );
    String::from_utf8(result.stdout).unwrap()
}

fn logs(home: &Path) -> String {
    fs::read_dir(home.join("data/logs"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap_or_default())
        .collect()
}

async fn usage(samples: &mut Subscription, containers: usize) -> EngineUsage {
    timeout(Duration::from_secs(12), async {
        loop {
            let event = samples.recv().await.expect("metrics subscription closed");
            if let Event::Metrics(sample) = event {
                let engine = sample.engine.expect("agent stats must remain readable");
                if sample.containers.len() == containers {
                    return engine;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no live sample with {containers} containers"))
}

pub(super) async fn run(client: &Client, docker: &Docker, home: &Path) {
    let hold = std::env::var("WISP_TEST_WATCH_HOLD_SECONDS")
        .map_or(6, |value| value.parse::<u64>().unwrap());
    assert!((6..=180).contains(&hold));
    let project = tokio::task::block_in_place(project);
    let file = project.path().join("compose.yaml");
    let args = [
        "compose",
        "-p",
        "wisp-test-watch",
        "-f",
        file.to_str().unwrap(),
    ];
    let started = Instant::now();
    command(docker, &[&args[..], &["up", "-d"]].concat(), 90);
    eprintln!("Compose up in {:?}", started.elapsed());
    // Send Stop on the same schedule for every build. Waiting for the walk to
    // finish first would hide the stall this case is intended to reproduce.
    let stop_at = tokio::time::Instant::now() + Duration::from_secs(hold);
    assert_eq!(command(docker, &["ps", "-q"], 10).lines().count(), 2);
    let mut samples = client.subscribe(Topic::Metrics).await.unwrap();
    let mut registered = false;
    let mut healthy = false;
    let mut missing = 0;
    while let Ok(event) = timeout_at(stop_at, samples.recv()).await {
        if let Event::Metrics(sample) = event.expect("metrics subscription closed") {
            if sample.engine.is_none() {
                missing += 1;
            }
            // Require a sample taken after the walk, even with buffered events.
            if registered {
                healthy = sample.engine.is_some() && sample.containers.len() == 2;
            } else {
                registered = logs(home).contains("file event coverage is partial");
            }
        }
    }
    eprintln!(
        "Watch report: {registered}, healthy afterwards: {healthy}, missing stats: {missing}",
    );
    eprintln!("Requesting Compose stop at {:?}", started.elapsed());
    let stop = Instant::now();
    command(docker, &[&args[..], &["stop"]].concat(), 25);
    eprintln!("Compose stop in {:?}", stop.elapsed());
    assert!(command(docker, &["ps", "-q"], 10).trim().is_empty());
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
    let idle = usage(&mut samples, 0).await;
    assert!(idle.memory.current >= idle.memory.used && idle.memory.current > 0);
    eprintln!("First engine sample with no containers: {idle:?}");
    let stop = Instant::now();
    timeout(Duration::from_secs(15), client.stop_engine())
        .await
        .expect("stopping the engine releases the watches")
        .unwrap();
    eprintln!("Engine stop in {:?}", stop.elapsed());
    assert_eq!(client.get_state().await.unwrap(), EngineState::Stopped);
    sleep(Duration::from_millis(500)).await;
    assert_eq!(client.get_state().await.unwrap(), EngineState::Stopped);
    let warm = Instant::now();
    assert_eq!(command(docker, &["ps", "-aq"], 45).lines().count(), 2);
    eprintln!("Lazy restart through docker ps in {:?}", warm.elapsed());
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
    // Sample several complete two-second intervals. The first reading after
    // Compose stop includes shutdown work and cannot describe steady idle CPU.
    sleep(Duration::from_secs(10)).await;
    let history = client.get_metrics().await.unwrap();
    assert!(history.len() >= 3);
    for sample in &history[history.len() - 3..] {
        assert!(sample.containers.is_empty());
        let engine = sample.engine.expect("fresh agent sample after restart");
        assert!(engine.cpu_percent.is_some_and(f64::is_finite));
        eprintln!("Idle engine after restart: {engine:?}");
    }
    let log = logs(home);
    for marker in ["Too many open files", "os error 24", "EMFILE"] {
        assert!(!log.contains(marker), "descriptor starvation: {marker}");
    }
    assert!(!log.contains("carrier I/O failed: timed out"));
    assert!(
        healthy,
        "bounded watch report and healthy stats before stop",
    );
    assert_eq!(missing, 0, "agent stats must remain readable under load");
}
