//! One coarse sample per eligible engine start. No queue, persistent identity or retry.
use std::{sync::Arc, time::Duration};

use serde::Serialize;
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep},
};
use wisp_core::{EngineState, Paths};
use wisp_platform::{vm_memory, wsl};

use crate::resources::{ResourceState, UsageSample};

const OBSERVE: Duration = Duration::from_secs(65);
const INTERVAL: Duration = Duration::from_secs(3600);
const MIB: u64 = 1 << 20;
const RELEASE: &str = concat!(
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR"),
    ".",
    env!("CARGO_PKG_VERSION_PATCH"),
);

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Start {
    Cold,
    Warm,
    #[default]
    Unknown,
    Failed,
}

#[derive(Default, Debug)]
struct Observation {
    start: Start,
    elapsed: Duration,
    memory: Option<u64>,
    cpu: Option<f64>,
    containers: Option<usize>,
}

// This is the entire wire allowlist. Never serialize a log, config, engine state or metrics object.
#[derive(Debug, Serialize)]
struct Report {
    schema: u8,
    release: &'static str,
    arch: &'static str,
    cores: Option<usize>,
    ram: Option<usize>,
    windows: &'static str,
    wsl: &'static str,
    start: Start,
    startup: usize,
    daemon_memory: Option<usize>,
    engine_memory: Option<usize>,
    engine_cpu: Option<usize>,
    containers: Option<usize>,
}

fn bucket<T: PartialOrd>(n: T, bounds: &[T]) -> usize {
    bounds.partition_point(|upper| *upper < n)
}

fn windows_family(version: &str) -> &'static str {
    let mut parts = version.split('.');
    match (
        parts.next(),
        parts.next(),
        parts.next().and_then(|v| v.parse::<u32>().ok()),
    ) {
        (Some("10"), Some("0"), Some(22000..)) => "11",
        (Some("10"), Some("0"), Some(_)) => "10",
        (_, _, Some(_)) => "other",
        _ => "unknown",
    }
}

fn wsl_major(version: &str) -> &'static str {
    match version.split('.').next() {
        Some("1") => "1",
        Some("2") => "2",
        Some("3") => "3",
        Some("") | None => "unknown",
        _ => "other",
    }
}

impl Report {
    fn new(observation: Observation, version: Option<&wsl::VersionReport>) -> Self {
        Self {
            schema: 1,
            release: RELEASE,
            arch: match std::env::consts::ARCH {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                _ => "other",
            },
            cores: std::thread::available_parallelism()
                .ok()
                .map(|n| bucket(n.get(), &[2, 4, 8, 16, 32])),
            ram: vm_memory::host_memory().map(|n| bucket(n.div_ceil(1 << 30), &[4, 8, 16, 32, 64])),
            windows: version
                .and_then(|v| v.windows.as_deref())
                .map_or("unknown", windows_family),
            wsl: version.map_or("unknown", |v| wsl_major(&v.wsl.to_string())),
            start: observation.start,
            startup: bucket(
                observation.elapsed.as_micros(),
                &[500, 1000, 1500, 2000, 3000, 4000, 6000, 10000, 30000].map(|ms| ms * 1000),
            ),
            daemon_memory: vm_memory::own_usage()
                .ok()
                .flatten()
                .map(|u| bucket(u.working_set.div_ceil(MIB), &[5, 10, 15, 20, 30, 50, 100])),
            engine_memory: observation
                .memory
                .map(|n| bucket(n.div_ceil(MIB), &[100, 200, 300, 500, 1024, 2048, 4096])),
            engine_cpu: observation
                .cpu
                .map(|n| bucket(n, &[1., 5., 10., 25., 50., 100., 200., 400.])),
            containers: observation
                .containers
                .map(|n| bucket(n, &[0, 1, 3, 5, 10, 20, 50])),
        }
    }
}

struct Sources {
    counts: watch::Sender<Option<usize>>,
    usage: watch::Sender<Option<UsageSample>>,
}

async fn observe(
    states: &mut watch::Receiver<EngineState>,
    sources: &Sources,
    detect_vm: fn() -> Start,
) -> Option<Observation> {
    states
        .wait_for(|s| *s == EngineState::Starting)
        .await
        .ok()?;
    let since = Instant::now();
    let kind = detect_vm();
    let result = states
        .wait_for(|s| *s != EngineState::Starting)
        .await
        .ok()?
        .clone();
    let mut sample = Observation {
        start: match result {
            EngineState::Running => kind,
            EngineState::Failed { .. } => Start::Failed,
            _ => return None,
        },
        elapsed: since.elapsed(),
        ..Observation::default()
    };
    // These are numeric outputs of existing polls. Never request a Docker connection here.
    let mut counts = sources.counts.subscribe();
    let mut usage = sources.usage.subscribe();
    let mut first: Option<UsageSample> = None;
    let deadline = sleep(OBSERVE);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => break,
            changed = usage.changed(), if sample.start != Start::Failed => {
                changed.ok()?;
                if let Some(reading) = *usage.borrow_and_update() {
                    let baseline = first.get_or_insert(reading);
                    sample.memory = Some(reading.memory);
                    let seconds = reading.at.duration_since(baseline.at).as_secs_f64();
                    if seconds > 0. {
                        sample.cpu = reading.cpu_usec.checked_sub(baseline.cpu_usec)
                            .map(|delta| delta as f64 / (seconds * 10_000.));
                    }
                }
            }
        }
    }
    if sample.start != Start::Failed && !states.has_changed().ok()? {
        if counts.has_changed().ok()? {
            sample.containers = *counts.borrow_and_update();
        }
    } else {
        sample.memory = None;
        sample.cpu = None;
    }
    Some(sample)
}

async fn run<F, Fut>(
    mut enabled: watch::Receiver<bool>,
    mut states: watch::Receiver<EngineState>,
    sources: Sources,
    detect_vm: fn() -> Start,
    mut deliver: F,
) where
    F: FnMut(Observation, watch::Receiver<bool>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    loop {
        if !*enabled.borrow_and_update() {
            if enabled.changed().await.is_err() {
                return;
            }
            continue;
        }
        let sample = tokio::select! {
            biased;
            changed = enabled.changed() => {
                if changed.is_err() { return; }
                continue;
            }
            sample = observe(&mut states, &sources, detect_vm) => sample,
        };
        if let Some(sample) = sample {
            deliver(sample, enabled.clone()).await;
            sleep(INTERVAL).await;
        } else if states.has_changed().is_err() {
            return;
        }
    }
}

fn valid_endpoint(url: &str) -> bool {
    url.parse::<ureq::http::Uri>().is_ok_and(|uri| {
        uri.scheme_str() == Some("https")
            && uri
                .authority()
                .is_some_and(|a| !a.as_str().contains('@') && !a.host().is_empty())
            && uri.path() == "/v1/reports"
            && uri.query().is_none()
            && !url.contains('#')
    })
}

fn permitted(enabled: &watch::Receiver<bool>) -> bool {
    // Even an off/on pair between polls invalidates the previous observation.
    *enabled.borrow() && matches!(enabled.has_changed(), Ok(false))
}

async fn deliver(url: &'static str, sample: Observation, enabled: watch::Receiver<bool>) {
    if !permitted(&enabled) {
        return;
    }
    let version = wsl::detect().await.ok().map(|info| info.version);
    if !permitted(&enabled) {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        let config = ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(5)))
            .user_agent("Wisp");
        #[cfg(windows)]
        let config = config.tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        );
        let report = Report::new(sample, version.as_ref());
        let Ok(body) = serde_json::to_vec(&report) else {
            return;
        };
        let request = config
            .build()
            .new_agent()
            .post(url)
            .header("Content-Type", "application/json");
        if permitted(&enabled) {
            let _ = request.send(body.as_slice());
        }
    })
    .await;
}

fn vm_state() -> Start {
    match vm_memory::vm_working_set() {
        Ok(Some(_)) => Start::Warm,
        Ok(None) => Start::Cold,
        Err(_) => Start::Unknown,
    }
}

pub fn spawn(
    paths: &Paths,
    enabled: watch::Receiver<bool>,
    states: watch::Receiver<EngineState>,
    resources: Arc<ResourceState>,
    counts: watch::Sender<Option<usize>>,
) -> Option<JoinHandle<()>> {
    let url = option_env!("WISP_TELEMETRY_URL").filter(|url| valid_endpoint(url))?;
    let exe = std::env::current_exe().ok()?;
    if !cfg!(windows)
        || exe.parent()?.canonicalize().ok()? != paths.bin_dir().canonicalize().ok()?
    {
        return None;
    }
    let sources = Sources {
        counts,
        usage: resources.usage.clone(),
    };
    Some(tokio::spawn(run(
        enabled,
        states,
        sources,
        vm_state,
        move |sample, enabled| deliver(url, sample, enabled),
    )))
}

#[cfg(test)]
#[path = "telemetry_tests.rs"]
mod tests;
