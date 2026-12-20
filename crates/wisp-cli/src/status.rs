use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use wisp_core::{
    ByteSize, Config, EngineState, ErrorCode, HasErrorCode,
    config::{EngineTransport, ReclaimMode, SizeLimit},
    resources::EngineStats,
    state::LazyStart,
};
use wisp_core::{disk::DiskReport, metrics::MetricsSample};
use wisp_ipc::{Client, ClientError, EngineVersions};

use crate::{
    output::{Painter, Table, Tone},
    session::Session,
    stats::{self, Screen},
};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusReport {
    pub cli_version: String,
    pub daemon: DaemonStatus,
    pub engine: Option<EngineState>,
    pub docker: Option<DockerVersion>,
    pub docker_error: Option<String>,
    pub active_transport: Option<String>,
    pub settings: Option<SettingsSummary>,
    /// `/wisp` in the engine VM, while it runs.
    pub usage: Option<EngineStats>,
}

/// The engine's versions as wisp-agent reports them through wispd. Status never sends a Docker
/// API request: it would count as engine use and keep an idle engine running (GH-83).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DockerVersion {
    pub version: String,
    pub containerd: Option<String>,
    pub agent: String,
}

impl DockerVersion {
    /// `None` when dockerd did not report its version.
    pub fn from_engine(versions: EngineVersions) -> Option<Self> {
        Some(Self {
            version: versions.dockerd?,
            containerd: versions.containerd,
            agent: versions.agent,
        })
    }

    fn summary(&self) -> String {
        match &self.containerd {
            Some(containerd) => format!("{}, containerd {containerd}", self.version),
            None => self.version.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonStatus {
    NotRunning,
    Unreachable {
        code: String,
        message: String,
    },
    Running {
        version: String,
        protocol_version: String,
    },
}

/// The configured engine settings.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettingsSummary {
    pub transport: EngineTransport,
    pub lazy_start: bool,
    pub idle_timeout: String,
    pub memory_max: Option<String>,
    pub memory_high: Option<String>,
    pub swap_max: Option<String>,
    pub cpus: Option<f32>,
    pub reclaim: ReclaimMode,
}

impl SettingsSummary {
    pub fn from_config(config: &Config) -> Self {
        let r = &config.resources;
        Self {
            transport: config.engine.transport,
            lazy_start: config.engine.lazy_start,
            idle_timeout: wisp_core::duration::format(config.engine.idle_timeout),
            memory_max: r.memory_max.map(SizeLimit::exact),
            memory_high: r.memory_high.map(ByteSize::exact),
            swap_max: r.swap_max.map(SizeLimit::exact),
            cpus: r.cpus,
            reclaim: r.reclaim,
        }
    }
}

impl StatusReport {
    fn new() -> Self {
        Self {
            cli_version: wisp_core::VERSION.to_owned(),
            daemon: DaemonStatus::NotRunning,
            engine: None,
            docker: None,
            docker_error: None,
            active_transport: None,
            settings: None,
            usage: None,
        }
    }
}

pub async fn gather(session: &Session) -> StatusReport {
    match session.connect().await {
        Ok(Some(client)) => gather_from(&client).await,
        Ok(None) => StatusReport::new(),
        Err(e) => StatusReport {
            daemon: DaemonStatus::Unreachable {
                code: e.code().to_string(),
                message: e.to_string(),
            },
            ..StatusReport::new()
        },
    }
}

async fn gather_from(client: &Client) -> StatusReport {
    let mut report = read_without_usage(client).await;
    if report.engine == Some(EngineState::Running) {
        report.usage = client.get_stats().await.ok();
    }
    report
}

/// A fresh report without the engine's memory, which `--watch` takes from the metrics instead.
async fn read_without_usage(client: &Client) -> StatusReport {
    let mut report = StatusReport::new();
    fill_from_daemon(&mut report, client).await;
    if report.engine == Some(EngineState::Running) {
        match client.get_engine_versions().await {
            Ok(versions) => {
                report.active_transport = versions.as_ref().and_then(|v| v.transport.clone());
                report.docker = versions.and_then(DockerVersion::from_engine);
            }
            Err(e) if e.code() == ErrorCode::UnknownMethod => {}
            Err(e) => report.docker_error = Some(e.to_string()),
        }
    }
    report
}

/// `wisp status --watch`: the status, read again with every metrics sample, and the live
/// resource use below it.
pub async fn watch(session: &Session) -> anyhow::Result<()> {
    let mut screen = Screen::default();
    watch_into(session, Painter::ansi(), |text| screen.show(&text)).await
}

/// [`watch`] with each screen handed to `show`. A wispd that publishes no metrics still gets
/// its status shown once, followed by the error.
pub async fn watch_into(
    session: &Session,
    painter: Painter,
    mut show: impl FnMut(String),
) -> anyhow::Result<()> {
    let client = match session.connect().await {
        Ok(Some(client)) => client,
        Ok(None) | Err(_) => {
            show(render(&gather(session).await, painter));
            return Ok(());
        }
    };
    let mut samples = match stats::subscribe(&client).await {
        Ok(samples) => samples,
        Err(e) => {
            show(render(&gather_from(&client).await, painter));
            return Err(e);
        }
    };
    let mut disks = Screen::default();
    while let Some(sample) = stats::next_sample(&mut samples).await {
        let report = read_without_usage(&client).await;
        let disk = if report.engine == Some(EngineState::Running) || sample.engine.is_none() {
            disks.disk(&sample)
        } else {
            disks = Screen::default();
            None
        };
        show(render_watch(&report, &sample, disk, painter));
    }
    Err(ClientError::Disconnected.into())
}

pub fn render_watch(
    report: &StatusReport,
    sample: &MetricsSample,
    disk: Option<&DiskReport>,
    painter: Painter,
) -> String {
    let report = StatusReport {
        usage: None,
        ..report.clone()
    };
    let mut out = render(&report, painter);
    let mut table = Table::default();
    if report.engine != Some(EngineState::Running) && sample.engine.is_some() {
        // The state request is newer than the metrics event.
        let host_only = MetricsSample {
            host: sample.host,
            ..MetricsSample::default()
        };
        stats::summary_rows(&mut table, &host_only, None, painter);
    } else {
        stats::summary_rows(&mut table, sample, disk, painter);
    }
    out.push('\n');
    out.push_str(&painter.paint(Tone::Bold, "Resource use"));
    out.push('\n');
    out.push_str(&table.render(painter));
    out
}

async fn fill_from_daemon(report: &mut StatusReport, client: &Client) {
    let server = &client.server();
    report.daemon = DaemonStatus::Running {
        version: server.server.version.clone(),
        protocol_version: server.protocol_version.to_string(),
    };
    match client.get_state().await {
        Ok(state) => report.engine = Some(state),
        Err(e) => {
            report.daemon = DaemonStatus::Unreachable {
                code: e.code().to_string(),
                message: e.to_string(),
            };
            return;
        }
    }
    if let Ok(config) = client.get_config().await {
        report.settings = Some(SettingsSummary::from_config(&config));
    }
}

pub fn render(report: &StatusReport, painter: Painter) -> String {
    let mut table = Table::default();
    match &report.daemon {
        DaemonStatus::NotRunning => {
            table.row("wispd", painter.paint(Tone::Warn, "not running"));
        }
        DaemonStatus::Unreachable { message, .. } => {
            table.row(
                "wispd",
                painter.paint(Tone::Bad, &format!("unreachable: {message}")),
            );
        }
        DaemonStatus::Running {
            version,
            protocol_version,
        } => {
            table.row(
                "wispd",
                format!(
                    "{} {}",
                    painter.paint(Tone::Good, "running"),
                    painter.paint(
                        Tone::Dim,
                        &format!("(version {version}, protocol {protocol_version})"),
                    ),
                ),
            );
        }
    }
    if let Some(engine) = &report.engine {
        let tone = match engine {
            EngineState::Running => Tone::Good,
            EngineState::Failed { .. } => Tone::Bad,
            _ => Tone::Warn,
        };
        let mut text = painter.paint(tone, &engine.to_string());
        if let (EngineState::Stopped | EngineState::NotInstalled, Some(settings)) =
            (engine, &report.settings)
            && settings.lazy_start
        {
            text.push_str(&painter.paint(Tone::Dim, " (starts on the first docker command)"));
        }
        table.row("engine", text);
    }
    if let (Some(EngineState::Running), Some(start)) = (
        &report.engine,
        report.usage.as_ref().and_then(|u| u.lazy_start.as_ref()),
    ) {
        table.row("started", started_line(start, unix_now()));
    }
    if let Some(docker) = &report.docker {
        table.row("docker", docker.summary());
    } else if let Some(error) = &report.docker_error {
        table.row("docker", painter.paint(Tone::Bad, error));
    }
    if let Some(usage) = &report.usage {
        table.row("memory", usage_line(usage, painter));
        table.row(
            "CPU time",
            format!(
                "{:.2}s used, {:.2}s throttled",
                usage.cpu_usage_usec as f64 / 1e6,
                usage.cpu_throttled_usec as f64 / 1e6,
            ),
        );
    }
    if let Some(settings) = &report.settings {
        let configured = enum_name(&settings.transport);
        let transport = match (&report.engine, &report.active_transport) {
            (Some(EngineState::Running), Some(active)) => {
                format!("{active} (configured {configured})")
            }
            _ => configured,
        };
        table.row("transport", transport);
        table.row("resources", resources_line(settings));
        table.row(
            "idle stop",
            if settings.idle_timeout == "0s" {
                "never".to_owned()
            } else {
                format!("after {}", settings.idle_timeout)
            },
        );
    }
    table.row("wisp", report.cli_version.clone());
    table.render(painter)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// `by docker.exe (pwsh.exe) 2m ago, GET /containers/json`
fn started_line(start: &LazyStart, now: u64) -> String {
    let age = now.saturating_sub(start.at);
    let age = if age >= 60 { age / 60 * 60 } else { age };
    format!(
        "by {} {} ago, {}",
        start.client,
        wisp_core::duration::format(Duration::from_secs(age)),
        start.request,
    )
}

fn usage_line(usage: &EngineStats, painter: Painter) -> String {
    let mut text = match usage.memory_max {
        Some(max) => format!("{} of {}", ByteSize(usage.memory_current), ByteSize(max)),
        None => format!("{} (no limit)", ByteSize(usage.memory_current)),
    };
    text.push_str(&format!(
        ", incl. {} file pages",
        ByteSize(usage.memory_file).approx(),
    ));
    if usage.oom_kills > 0 {
        let kills = match usage.oom_kills {
            1 => "1 process killed".to_owned(),
            n => format!("{n} processes killed"),
        };
        text.push_str(&painter.paint(Tone::Bad, &format!(", {kills} out of memory")));
    }
    text
}

fn resources_line(settings: &SettingsSummary) -> String {
    let mut parts = Vec::new();
    match &settings.memory_max {
        Some(max) => parts.push(format!("memory max {max}")),
        None => parts.push("memory max half the VM".to_owned()),
    }
    if let Some(high) = &settings.memory_high {
        parts.push(format!("memory high {high}"));
    }
    if let Some(swap) = &settings.swap_max {
        parts.push(format!("swap {swap}"));
    }
    if let Some(cpus) = settings.cpus {
        parts.push(format!("{cpus} CPUs"));
    }
    parts.push(format!("reclaim {}", enum_name(&settings.reclaim)));
    parts.join(", ")
}

fn enum_name<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> StatusReport {
        let mut config = Config::default();
        config.resources.memory_max = Some(ByteSize::gib(4).into());
        config.resources.cpus = Some(2.0);
        StatusReport {
            cli_version: "0.1.0".to_owned(),
            daemon: DaemonStatus::Running {
                version: "0.1.0".to_owned(),
                protocol_version: "1.0".to_owned(),
            },
            engine: Some(EngineState::Running),
            docker: Some(DockerVersion {
                version: "29.1.3".to_owned(),
                containerd: Some("v2.2.1".to_owned()),
                agent: "0.1.0".to_owned(),
            }),
            docker_error: None,
            active_transport: Some("stdio".to_owned()),
            settings: Some(SettingsSummary::from_config(&config)),
            usage: Some(EngineStats {
                memory_current: 300 << 20,
                memory_max: Some(4 << 30),
                memory_file: 100 << 20,
                vm_memory: Some(16 << 30),
                oom_kills: 0,
                cpu_usage_usec: 1_500_000,
                cpu_throttled_usec: 0,
                last_reclaim: None,
                lazy_start: None,
            }),
        }
    }

    #[test]
    fn renders_a_running_engine() {
        let text = render(&running(), Painter::plain());
        assert_eq!(
            text,
            "wispd      running (version 0.1.0, protocol 1.0)\n\
             engine     running\n\
             docker     29.1.3, containerd v2.2.1\n\
             memory     300MiB of 4GiB, incl. 100MiB file pages\n\
             CPU time   1.50s used, 0.00s throttled\n\
             transport  stdio (configured auto)\n\
             resources  memory max 4GiB, 2 CPUs, reclaim gentle\n\
             idle stop  after 5m\n\
             wisp       0.1.0\n",
        );
    }

    fn lazy_start(at: u64) -> LazyStart {
        LazyStart {
            at,
            client: wisp_core::state::ApiClient {
                pid: Some(4321),
                exe: Some("docker.exe".to_owned()),
                parent: Some("pwsh.exe".to_owned()),
            },
            request: "GET /containers/json".to_owned(),
        }
    }

    #[test]
    fn the_started_line_names_client_age_and_request() {
        let start = lazy_start(1_000);
        assert_eq!(
            started_line(&start, 1_000),
            "by docker.exe (pwsh.exe) 0s ago, GET /containers/json",
        );
        assert_eq!(
            started_line(&start, 1_042),
            "by docker.exe (pwsh.exe) 42s ago, GET /containers/json",
        );
        assert_eq!(
            started_line(&start, 1_000 + 3_725),
            "by docker.exe (pwsh.exe) 1h2m ago, GET /containers/json",
        );
        assert_eq!(
            started_line(&start, 10),
            "by docker.exe (pwsh.exe) 0s ago, GET /containers/json",
            "a clock that went back",
        );
    }

    #[test]
    fn a_lazily_started_engine_names_its_client() {
        let mut report = running();
        if let Some(usage) = report.usage.as_mut() {
            usage.lazy_start = Some(lazy_start(unix_now()));
        }
        let text = render(&report, Painter::plain());
        let started = text
            .lines()
            .skip_while(|line| !line.starts_with("engine "))
            .nth(1)
            .unwrap_or_default();
        assert!(
            started.starts_with("started    by docker.exe (pwsh.exe) ")
                && started.ends_with(" ago, GET /containers/json"),
            "{text}",
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["usage"]["lazy_start"]["client"]["exe"], "docker.exe");
        assert!(!render(&running(), Painter::plain()).contains("started"));
        report.engine = Some(EngineState::Stopping);
        assert!(!render(&report, Painter::plain()).contains("started"));
    }

    #[test]
    fn oom_kills_and_the_default_cap_are_shown() {
        let mut report = running();
        if let Some(usage) = report.usage.as_mut() {
            usage.oom_kills = 2;
            usage.memory_max = None;
        }
        report.settings = Some(SettingsSummary::from_config(&Config::default()));
        let text = render(&report, Painter::plain());
        assert!(
            text.contains(
                "memory     300MiB (no limit), incl. 100MiB file pages, \
                 2 processes killed out of memory\n",
            ),
            "{text}",
        );
        assert!(
            text.contains("resources  memory max half the VM, reclaim gentle\n"),
            "{text}",
        );
    }

    #[test]
    fn engine_versions_without_dockerd_show_no_docker_row() {
        let versions = |dockerd: Option<&str>| EngineVersions {
            transport: None,
            agent: "0.1.0".to_owned(),
            dockerd: dockerd.map(str::to_owned),
            containerd: None,
        };
        assert_eq!(DockerVersion::from_engine(versions(None)), None);
        let docker = DockerVersion::from_engine(versions(Some("29.1.3"))).unwrap();
        assert_eq!(docker.summary(), "29.1.3");
    }

    #[test]
    fn watch_replaces_the_memory_row_with_live_use() {
        let sample = MetricsSample {
            host: wisp_core::metrics::HostUsage {
                wispd: Some(wisp_core::metrics::ProcessUsage {
                    working_set: 20 << 20,
                    cpu_percent: Some(0.5),
                }),
                vmmem: None,
            },
            ..MetricsSample::default()
        };
        let text = render_watch(&running(), &sample, None, Painter::plain());
        assert!(!text.contains("memory     300MiB"), "{text}");
        assert!(
            text.ends_with(
                "wisp       0.1.0\n\nResource use\nwispd   20MiB memory, 0.50% CPU\n\
                 engine  metrics unavailable\n",
            ),
            "{text}",
        );
    }

    #[test]
    fn watch_hides_a_late_engine_sample_after_a_stop() {
        let mut report = running();
        report.engine = Some(EngineState::Stopped);
        let sample = MetricsSample {
            engine: Some(wisp_core::metrics::EngineUsage {
                cpu_percent: Some(12.5),
                ..wisp_core::metrics::EngineUsage::default()
            }),
            ..MetricsSample::default()
        };
        let text = render_watch(&report, &sample, None, Painter::plain());
        assert!(!text.contains("12.50% CPU"), "{text}");
    }

    #[test]
    fn renders_a_missing_daemon() {
        let report = StatusReport {
            daemon: DaemonStatus::NotRunning,
            engine: None,
            docker: None,
            settings: None,
            usage: None,
            ..running()
        };
        assert_eq!(
            render(&report, Painter::plain()),
            "wispd  not running\nwisp   0.1.0\n",
        );
    }

    #[test]
    fn a_stopped_lazy_engine_says_how_it_starts() {
        let report = StatusReport {
            engine: Some(EngineState::Stopped),
            docker: None,
            ..running()
        };
        let text = render(&report, Painter::plain());
        assert!(
            text.contains("engine     stopped (starts on the first docker command)"),
            "{text}",
        );
    }

    #[test]
    fn json_field_names_are_stable() {
        let json = serde_json::to_value(running()).unwrap();
        assert_eq!(json["daemon"]["status"], "running");
        assert_eq!(json["daemon"]["protocol_version"], "1.0");
        assert_eq!(json["engine"]["status"], "running");
        assert_eq!(json["docker"]["version"], "29.1.3");
        assert_eq!(json["settings"]["memory_max"], "4GiB");
        assert_eq!(json["settings"]["transport"], "auto");
        assert_eq!(json["active_transport"], "stdio");
        assert_eq!(json["settings"]["memory_high"], serde_json::Value::Null);
        let missing = serde_json::to_value(StatusReport {
            daemon: DaemonStatus::NotRunning,
            engine: None,
            docker: None,
            settings: None,
            usage: None,
            ..running()
        })
        .unwrap();
        assert_eq!(
            missing["daemon"],
            serde_json::json!({ "status": "not_running" }),
        );
        assert_eq!(missing["engine"], serde_json::Value::Null);
    }
}
