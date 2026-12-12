use std::path::Path;

use serde::Serialize;
use wisp_core::EngineState;
use wisp_engine::context::{WISP_CONTEXT, WISP_ENGINE_HOST};
use wisp_platform::{probe::PipeState, wsl::WslError};

use crate::{
    context::{ContextReport, Source},
    facts::{
        DaemonFacts, DockerCliFacts, DockerConfigFacts, DockerDesktopFacts, Facts, PingFacts,
        PipeFacts, Problem, Registration,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Skipped,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckId {
    Wsl,
    WslDefaultVersion,
    Virtualization,
    WslDefaultDistro,
    WslSettings,
    Distro,
    Config,
    Daemon,
    Engine,
    EnginePipe,
    EnginePing,
    BindMounts,
    PublishedPorts,
    HostGateway,
    WindowsFirewall,
    Disk,
    DockerContext,
    DefaultPipe,
    DockerCli,
    CredsStore,
    DockerDesktop,
}

impl CheckId {
    pub fn title(self) -> &'static str {
        match self {
            Self::Wsl => "WSL",
            Self::WslDefaultVersion => "WSL default version",
            Self::Virtualization => "Virtualization",
            Self::WslSettings => "Shared WSL settings",
            Self::WslDefaultDistro => "WSL default distro",
            Self::Distro => "Wisp distro",
            Self::Config => "Wisp config",
            Self::Daemon => "wispd",
            Self::Engine => "Engine",
            Self::EnginePipe => "Docker API pipe",
            Self::EnginePing => "Docker API ping",
            Self::BindMounts => "Windows bind mounts",
            Self::PublishedPorts => "Published ports",
            Self::HostGateway => "Host gateway settings",
            Self::WindowsFirewall => "Windows Firewall",
            Self::Disk => "Engine disk",
            Self::DockerContext => "docker context",
            Self::DefaultPipe => "docker_engine pipe",
            Self::DockerCli => "docker CLI",
            Self::CredsStore => "Credential store",
            Self::DockerDesktop => "Docker Desktop",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub id: CheckId,
    pub title: &'static str,
    pub status: Status,
    pub summary: String,
    pub hint: Option<String>,
}

impl Check {
    fn new(id: CheckId, status: Status, summary: impl Into<String>) -> Self {
        Self {
            id,
            title: id.title(),
            status,
            summary: summary.into(),
            hint: None,
        }
    }

    fn ok(id: CheckId, summary: impl Into<String>) -> Self {
        Self::new(id, Status::Ok, summary)
    }

    fn warn(id: CheckId, summary: impl Into<String>) -> Self {
        Self::new(id, Status::Warn, summary)
    }

    fn error(id: CheckId, summary: impl Into<String>) -> Self {
        Self::new(id, Status::Error, summary)
    }

    fn skipped(id: CheckId, summary: impl Into<String>) -> Self {
        Self::new(id, Status::Skipped, summary)
    }

    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    fn problem(id: CheckId, status: Status, problem: &Problem) -> Self {
        Self {
            hint: problem.hint.clone(),
            ..Self::new(id, status, problem.message.clone())
        }
    }
}

pub fn evaluate(facts: &Facts) -> Vec<Check> {
    let mut checks = wsl(facts);
    checks.push(default_distro(&facts.default_distro));
    checks.push(distro(facts));
    checks.push(config(facts));
    checks.push(daemon(&facts.daemon));
    checks.push(engine(&facts.daemon));
    checks.push(engine_pipe(&facts.engine_pipe, &facts.daemon));
    checks.push(engine_ping(&facts.ping));
    checks.push(docker_context(&facts.context));
    checks.push(default_pipe(&facts.default_pipe));
    checks.push(docker_cli(&facts.docker_cli));
    checks.push(creds_store(&facts.docker_config, &facts.docker_cli));
    checks.push(docker_desktop(&facts.docker_desktop));
    checks.push(bind_mounts(facts));
    checks.push(published_ports(facts));
    checks.push(host_gateway(facts));
    checks.push(windows_firewall(facts));
    checks.push(disk(facts));
    checks.push(match &facts.wsl_settings {
        Ok(values) => Check::ok(CheckId::WslSettings, &values.summary),
        Err(error) => Check::skipped(
            CheckId::WslSettings,
            format!("Cannot read .wslconfig: {error}"),
        ),
    });
    checks
}

fn windows_firewall(facts: &Facts) -> Check {
    use wisp_platform::firewall::InboundPolicy;

    let id = CheckId::WindowsFirewall;
    let Some(profiles) = &facts.firewall else {
        return Check::skipped(id, "Cannot read Windows Firewall policy");
    };
    if profiles.is_empty() {
        return Check::skipped(id, "No active firewall profiles");
    }
    let summary = profiles
        .iter()
        .map(|profile| {
            let policy = match profile.inbound {
                InboundPolicy::Disabled => "firewall disabled",
                InboundPolicy::BlockAll => "blocks all inbound connections",
                InboundPolicy::BlockByDefault => "blocks inbound by default",
                InboundPolicy::AllowByDefault => "allows inbound by default",
            };
            format!("{}: {policy}", profile.name)
        })
        .collect::<Vec<_>>()
        .join(". ");
    if profiles
        .iter()
        .any(|p| p.inbound == InboundPolicy::BlockAll)
    {
        Check::warn(id, summary).hint(
            "Check which profile applies to the WSL interface. Blocking all inbound connections overrides allow rules on that profile. Review the policy with your administrator.",
        )
    } else {
        Check::ok(id, summary)
            .hint("Individual port rules and Hyper-V firewall policy are separate.")
    }
}

fn disk(facts: &Facts) -> Check {
    use wisp_core::ByteSize;
    let id = CheckId::Disk;
    let report = match &facts.disk {
        Ok(report) => report,
        Err(error) => return Check::skipped(id, error),
    };
    let Some(host) = &report.host else {
        return Check::skipped(id, "host drive is unavailable");
    };
    let allocation = report.vhdx.as_ref().map_or_else(
        || "engine disk not installed".to_owned(),
        |vhdx| format!("{} allocated", ByteSize(vhdx.allocated_bytes).approx()),
    );
    let summary = format!(
        "{allocation}, {} free of {} on the host drive",
        ByteSize(host.free_bytes).approx(),
        ByteSize(host.total_bytes).approx(),
    );
    if host.is_low() {
        return Check::warn(id, summary).hint(
            "Free space on the engine drive. Run `wisp disk usage` to see what occupies the disk.",
        );
    }
    Check::ok(id, summary)
}

fn host_gateway(facts: &Facts) -> Check {
    let id = CheckId::HostGateway;
    match facts.inject_host_names {
        None => return Check::skipped(id, "cannot read Wisp config"),
        Some(false) => {
            return Check::skipped(id, "automatic host.docker.internal mappings are off");
        }
        Some(true) => {}
    }
    let mut check = gateway_mode(id, facts);
    if facts.gateway_override {
        check
            .summary
            .push_str(" A manual Docker host gateway overrides Wisp's address selection.");
        let hint = check.hint.get_or_insert_with(String::new);
        if !hint.is_empty() {
            hint.push(' ');
        }
        hint.push_str("Check host-gateway-ip or host-gateway-ips under docker.daemon. Verify the destination after network changes.");
    }
    check
}

fn gateway_mode(id: CheckId, facts: &Facts) -> Check {
    let Ok(settings) = &facts.wsl_settings else {
        return Check::skipped(id, "Cannot read the requested WSL network mode.");
    };
    match settings.networking_mode.as_deref() {
        Some("mirrored") if settings.host_address_loopback != Some(true) => {
            Check::warn(id, "Mirrored networking requested without hostAddressLoopback. Containers may not reach Windows through host.docker.internal.")
                .hint("Review the shared setting with `wisp config wsl hostAddressLoopback true`. This previews a change for all WSL distros. Check the Windows service binding and inbound firewall rule for its port.")
        }
        Some("mirrored") => Check::ok(id, "Mirrored networking and hostAddressLoopback requested. Reachability untested."),
        Some("none") => Check::warn(id, "WSL networking is configured off.")
            .hint("Review networkingMode before using host.docker.internal."),
        Some("nat") | None => Check::ok(id, "Host mappings enabled. Windows reachability untested.")
            .hint("In NAT mode the service must listen on the Windows host address and its firewall rule must allow the port from WSL. A loopback-only listener is unreachable."),
        _ => Check::skipped(id, "no gateway check for the requested WSL networking mode"),
    }
}

fn published_ports(facts: &Facts) -> Check {
    let id = CheckId::PublishedPorts;
    let Some(ports) = &facts.published_ports else {
        return Check::skipped(id, "requires a list of running containers");
    };
    let mut counts = format!(
        "{} TCP reachable, {} failed, {} untested",
        ports.reachable,
        ports.failed.len(),
        ports.skipped(),
    );
    if ports.skipped() > 0 {
        let reasons = [
            (ports.udp, "UDP"),
            (ports.other_protocol, "other protocol"),
            (ports.unsupported_address, "non-loopback or unknown address"),
            (ports.incomplete, "incomplete TCP checks"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect::<Vec<_>>()
        .join(", ");
        counts.push_str(&format!(" ({reasons})"));
    }
    if !ports.failed.is_empty() {
        let failed = ports
            .failed
            .iter()
            .take(5)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Check::warn(id, format!("{counts}. Connection failed at {failed}")).hint(
            "Check docker port, the listener inside the container, WSL forwarding and firewall rules.",
        );
    }
    if ports.skipped() > 0 {
        return Check::skipped(id, counts).hint(
            "Test non-loopback binds, UDP and any remaining ports with the application's client.",
        );
    }
    Check::ok(id, counts)
}

fn bind_mounts(facts: &Facts) -> Check {
    let id = CheckId::BindMounts;
    let Some(mounts) = &facts.bind_mounts else {
        return Check::skipped(
            id,
            "requires a valid config and a list of running containers",
        );
    };
    if mounts.threshold_mib == 0 {
        return Check::skipped(id, "disabled by docker.bind_mount_warn_mib");
    }
    if mounts.large > 0 {
        let message = format!(
            "Windows bind sources reaching {} MiB or more: at least {}",
            mounts.threshold_mib, mounts.large,
        );
        return Check::warn(id, message).hint(
            "Use docker inspect to find /mnt/<drive> sources. Keep dependencies in named volumes and enable polling if edits go unnoticed.",
        );
    }
    if mounts.incomplete {
        return Check::skipped(
            id,
            "could not measure all Windows bind sources within the scan limits",
        );
    }
    Check::ok(
        id,
        format!(
            "No Windows bind source reached {} MiB",
            mounts.threshold_mib,
        ),
    )
}

fn wsl(facts: &Facts) -> Vec<Check> {
    let info = match &facts.wsl {
        Ok(info) => info,
        Err(problem) => {
            let skipped = "skipped: WSL is not usable";
            return vec![
                Check::problem(CheckId::Wsl, Status::Error, problem),
                Check::skipped(CheckId::WslDefaultVersion, skipped),
                Check::skipped(CheckId::Virtualization, skipped),
            ];
        }
    };
    let problems = info.problems();
    let find = |wanted: fn(&WslError) -> bool| problems.iter().find(|p| wanted(p));
    let version = match find(|p| matches!(p, WslError::TooOld { .. })) {
        Some(too_old) => Check::problem(CheckId::Wsl, Status::Error, &Problem::from(too_old)),
        None => Check::ok(
            CheckId::Wsl,
            match &info.version.kernel {
                Some(kernel) => format!("WSL {}, kernel {kernel}", info.version.wsl),
                None => format!("WSL {}", info.version.wsl),
            },
        ),
    };
    let default_version = match find(|p| matches!(p, WslError::Wsl1Default)) {
        Some(wsl1) => Check::problem(
            CheckId::WslDefaultVersion,
            Status::Warn,
            &Problem::from(wsl1),
        ),
        None => Check::ok(CheckId::WslDefaultVersion, "new distros use WSL 2"),
    };
    let virtualization = match (
        info.virtualization,
        find(|p| matches!(p, WslError::VirtualizationDisabled)),
    ) {
        (_, Some(disabled)) => Check::problem(
            CheckId::Virtualization,
            Status::Error,
            &Problem::from(disabled),
        ),
        (Some(true), None) => Check::ok(CheckId::Virtualization, "available"),
        (_, None) => Check::skipped(CheckId::Virtualization, "cannot be determined here"),
    };
    vec![version, default_version, virtualization]
}

fn default_distro(found: &Result<Option<String>, String>) -> Check {
    match found {
        Ok(Some(name)) if name.starts_with("docker-desktop") => Check::warn(
            CheckId::WslDefaultDistro,
            format!("the default WSL distro is Docker Desktop's `{name}`"),
        )
        .hint(
            "`wsl` without `-d` opens Docker Desktop's distro. Pick your own with `wsl --set-default <distro>`.",
        ),
        Ok(Some(name)) => Check::ok(CheckId::WslDefaultDistro, format!("`{name}`")),
        Ok(None) => Check::ok(CheckId::WslDefaultDistro, "none set"),
        Err(e) => Check::skipped(CheckId::WslDefaultDistro, format!("cannot read it: {e}")),
    }
}

fn distro(facts: &Facts) -> Check {
    let name = &facts.distro.name;
    match &facts.distro.registration {
        Ok(Registration::NotRegistered) => Check::ok(
            CheckId::Distro,
            format!("`{name}` is not installed yet; `wisp start` installs it"),
        ),
        Ok(Registration::Managed { base_path }) => Check::ok(
            CheckId::Distro,
            format!("`{name}` is managed by Wisp ({})", base_path.display()),
        ),
        Ok(Registration::Foreign { problem }) => {
            Check::problem(CheckId::Distro, Status::Error, problem)
        }
        Err(problem) => Check::problem(CheckId::Distro, Status::Warn, problem),
    }
}

fn config(facts: &Facts) -> Check {
    let path = facts.config_path.display();
    match &facts.config {
        Ok(unknown) if unknown.is_empty() => Check::ok(CheckId::Config, format!("{path} is valid")),
        Ok(unknown) => Check::warn(
            CheckId::Config,
            format!("{path} has unknown settings: {}", unknown.join(", ")),
        )
        .hint("Wisp ignores them. Check them for typos or remove them."),
        Err(problem) => Check::error(CheckId::Config, problem.message.clone()).hint(format!(
            "Fix {path}; until then wispd keeps its last valid settings.",
        )),
    }
}

fn daemon(facts: &DaemonFacts) -> Check {
    match facts {
        DaemonFacts::NotRunning => Check::warn(CheckId::Daemon, "wispd is not running")
            .hint("Run `wisp start`. Wisp starts wispd at login once it is installed."),
        DaemonFacts::Unreachable(problem) => {
            Check::problem(CheckId::Daemon, Status::Error, problem)
        }
        DaemonFacts::Running {
            version,
            protocol_version,
            ..
        } => Check::ok(
            CheckId::Daemon,
            format!("running, version {version}, protocol {protocol_version}"),
        ),
    }
}

fn engine(facts: &DaemonFacts) -> Check {
    let DaemonFacts::Running {
        state, lazy_start, ..
    } = facts
    else {
        return Check::skipped(CheckId::Engine, "skipped: wispd is not running");
    };
    match state {
        Err(problem) => Check::problem(CheckId::Engine, Status::Error, problem),
        Ok(EngineState::Failed { code, message }) => {
            Check::error(CheckId::Engine, format!("failed ({code}): {message}"))
                .hint("See `wisp logs --engine`, then run `wisp restart`.")
        }
        Ok(state @ (EngineState::Stopped | EngineState::NotInstalled)) => {
            if lazy_start.unwrap_or(false) {
                Check::ok(
                    CheckId::Engine,
                    format!("{state}; it starts on the first docker command"),
                )
            } else {
                Check::ok(CheckId::Engine, format!("{state}; run `wisp start`"))
            }
        }
        Ok(state) => Check::ok(CheckId::Engine, state.to_string()),
    }
}

fn served_by(pipe: &PipeFacts, pid: u32) -> String {
    match &pipe.server {
        Some(name) => format!("{name} (pid {pid})"),
        None => format!("pid {pid}"),
    }
}

fn is_wispd(name: Option<&str>) -> bool {
    name.is_some_and(|n| n.eq_ignore_ascii_case("wispd.exe") || n == "wispd")
}

pub fn is_docker_desktop_process(name: &str) -> bool {
    name.eq_ignore_ascii_case("Docker Desktop.exe")
        || name.to_ascii_lowercase().starts_with("com.docker.")
}

fn engine_pipe(pipe: &PipeFacts, daemon: &DaemonFacts) -> Check {
    let address = format!(r"\\.\pipe\{}", pipe.name);
    let wispd_running = matches!(daemon, DaemonFacts::Running { .. });
    match &pipe.state {
        Err(e) => Check::error(CheckId::EnginePipe, format!("cannot probe {address}: {e}")),
        Ok(PipeState::Served { pid }) if is_wispd(pipe.server.as_deref()) => Check::ok(
            CheckId::EnginePipe,
            format!("{address} is served by {}", served_by(pipe, *pid)),
        ),
        Ok(PipeState::Served { pid }) => Check::error(
            CheckId::EnginePipe,
            format!(
                "{address} is served by {}, not by wispd",
                served_by(pipe, *pid),
            ),
        )
        .hint("Quit that program; docker clients using the wisp context would talk to it."),
        Ok(PipeState::Absent) if wispd_running => Check::error(
            CheckId::EnginePipe,
            format!("wispd runs but does not serve {address}"),
        )
        .hint("See `wisp logs --daemon` for why the Docker API pipe could not be created."),
        Ok(PipeState::Absent) => {
            Check::skipped(CheckId::EnginePipe, "skipped: wispd is not running")
        }
        Ok(PipeState::Busy) => Check::warn(
            CheckId::EnginePipe,
            format!("{address} exists, but all its instances are busy"),
        ),
        Ok(PipeState::Denied) => Check::error(
            CheckId::EnginePipe,
            format!("{address} belongs to another account"),
        )
        .hint("Another user's Wisp or another program holds the pipe name."),
    }
}

fn engine_ping(ping: &PingFacts) -> Check {
    match ping {
        PingFacts::Skipped(reason) => {
            Check::skipped(CheckId::EnginePing, format!("skipped: {reason}"))
        }
        PingFacts::Answered(ping) => Check::ok(
            CheckId::EnginePing,
            format!(
                "/_ping answered (API {}, {})",
                ping.api_version.as_deref().unwrap_or("unknown"),
                ping.os_type.as_deref().unwrap_or("unknown OS"),
            ),
        ),
        PingFacts::Failed(e) => Check::error(CheckId::EnginePing, format!("/_ping failed: {e}"))
            .hint("See `wisp logs --engine`, then run `wisp restart`."),
    }
}

fn docker_context(context: &Result<ContextReport, Problem>) -> Check {
    let report = match context {
        Ok(report) => report,
        Err(problem) => return Check::problem(CheckId::DockerContext, Status::Error, problem),
    };
    if report.is_wisp {
        return match report.wisp_context_host.as_deref() {
            Some(WISP_ENGINE_HOST) => Check::ok(
                CheckId::DockerContext,
                format!(
                    "docker uses `{WISP_CONTEXT}` ({})",
                    report.source.describe(),
                ),
            ),
            other => Check::warn(
                CheckId::DockerContext,
                format!(
                    "the `{WISP_CONTEXT}` context points at {}, not {WISP_ENGINE_HOST}",
                    other.unwrap_or("no endpoint"),
                ),
            )
            .hint("Run `wisp context use` to repair it."),
        };
    }
    if report.changed_from_wisp {
        return Check::warn(
            CheckId::DockerContext,
            format!(
                "docker context changed from `{WISP_CONTEXT}` to `{}` ({})",
                report.name,
                report.source.describe(),
            ),
        )
        .hint("Docker Desktop can reset the context when it starts or quits. Run `wisp context use wisp` to switch back.");
    }
    let summary = format!(
        "docker uses `{}` ({}), not `{WISP_CONTEXT}`",
        report.name,
        report.source.describe(),
    );
    let hint = match report.source {
        Source::DockerHostEnv => {
            "Unset DOCKER_HOST, or set it to npipe:////./pipe/wisp_engine.".to_owned()
        }
        Source::DockerContextEnv => "Unset DOCKER_CONTEXT, or set it to wisp.".to_owned(),
        Source::ConfigFile | Source::Default => {
            let missing = if report.wisp_context_host.is_none() {
                " It also creates the `wisp` context."
            } else {
                ""
            };
            format!("Run `wisp context use` to switch docker to Wisp.{missing}")
        }
    };
    Check::warn(CheckId::DockerContext, summary).hint(hint)
}

fn default_pipe(pipe: &PipeFacts) -> Check {
    let address = format!(r"\\.\pipe\{}", pipe.name);
    match &pipe.state {
        Err(e) => Check::skipped(CheckId::DefaultPipe, format!("cannot probe {address}: {e}")),
        Ok(PipeState::Absent) => Check::ok(
            CheckId::DefaultPipe,
            "nobody serves it; tools that ignore docker contexts need DOCKER_HOST",
        ),
        Ok(PipeState::Served { pid }) if is_wispd(pipe.server.as_deref()) => Check::ok(
            CheckId::DefaultPipe,
            format!("served by Wisp ({})", served_by(pipe, *pid)),
        ),
        Ok(PipeState::Served { pid })
            if pipe.server.as_deref().is_some_and(is_docker_desktop_process) =>
        {
            Check::warn(
                CheckId::DefaultPipe,
                format!("Docker Desktop serves {address} ({})", served_by(pipe, *pid)),
            )
            .hint("Tools that ignore docker contexts reach Docker Desktop, not Wisp. Quit Docker Desktop, or set DOCKER_HOST=npipe:////./pipe/wisp_engine for them.")
        }
        Ok(PipeState::Served { pid }) => Check::warn(
            CheckId::DefaultPipe,
            format!("{address} is served by {}", served_by(pipe, *pid)),
        )
        .hint("Tools that ignore docker contexts reach that engine, not Wisp."),
        Ok(PipeState::Busy | PipeState::Denied) => Check::warn(
            CheckId::DefaultPipe,
            format!("another engine serves {address}"),
        )
        .hint("Tools that ignore docker contexts reach that engine, not Wisp. Is Docker Desktop running?"),
    }
}

pub fn is_docker_desktop_cli(path: &Path) -> bool {
    let dir = path
        .parent()
        .map(|dir| {
            dir.to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    dir.trim_end_matches('\\')
        .ends_with(r"\docker\resources\bin")
}

fn in_any(path: &Path, dirs: &[std::path::PathBuf]) -> bool {
    path.parent().is_some_and(|parent| {
        dirs.iter()
            .any(|dir| wisp_platform::wsl::same_dir(parent, dir))
    })
}

fn docker_cli(cli: &DockerCliFacts) -> Check {
    let Some(first) = cli.on_path.first() else {
        return Check::warn(CheckId::DockerCli, "no docker CLI on PATH")
            .hint("Install Wisp with its docker CLI bundle, or put a docker CLI on PATH.");
    };
    if in_any(first, &cli.wisp_dirs) {
        return Check::ok(CheckId::DockerCli, format!("Wisp's {}", first.display()));
    }
    if is_docker_desktop_cli(first) {
        return Check::warn(
            CheckId::DockerCli,
            format!("Docker Desktop's {} comes first on PATH", first.display()),
        )
        .hint("It works with the wisp context, but its version and plugins can differ from Wisp's. Docker Desktop's folder is in the system PATH, which Windows searches before your user PATH; uninstalling Docker Desktop, or removing its folder from the system PATH as an administrator, puts Wisp's CLI first.");
    }
    Check::ok(CheckId::DockerCli, first.display().to_string())
}

fn creds_store(config: &Result<DockerConfigFacts, Problem>, cli: &DockerCliFacts) -> Check {
    let config = match config {
        Ok(config) => config,
        Err(problem) => return Check::problem(CheckId::CredsStore, Status::Warn, problem),
    };
    if config.uses_desktop_helper {
        let (source, action) = if config.creds_store.as_deref() == Some("desktop") {
            (
                "credsStore",
                "set \"credsStore\": \"wincred\" and update any desktop entries in credHelpers",
            )
        } else {
            (
                "A registry in credHelpers",
                "replace desktop with wincred only in the affected credHelpers entries",
            )
        };
        let fix = format!(
            "Use Wisp migration or {action} in {}. Log in again if needed.",
            config.path.display(),
        );
        return if cli.desktop_helper_on_path {
            Check::warn(
                CheckId::CredsStore,
                format!("{source} uses Docker Desktop's credential helper"),
            )
            .hint(format!(
                "Affected logins will stop working after Docker Desktop is removed. {fix}",
            ))
        } else {
            Check::error(
                CheckId::CredsStore,
                format!("{source} requires docker-credential-desktop, which is missing from PATH"),
            )
            .hint(fix)
        };
    }
    match config.creds_store.as_deref() {
        Some(store) => Check::ok(CheckId::CredsStore, format!("credsStore is `{store}`")),
        None => Check::ok(
            CheckId::CredsStore,
            "No default credential store configured",
        ),
    }
}

fn docker_desktop(dd: &DockerDesktopFacts) -> Check {
    if !dd.running.is_empty() {
        return Check::warn(
            CheckId::DockerDesktop,
            format!("Docker Desktop is running ({})", dd.running.join(", ")),
        )
        .hint("Both engines use memory. Quit Docker Desktop while you use Wisp, and turn off its start at login.");
    }
    match &dd.installed {
        Some(path) => Check::ok(
            CheckId::DockerDesktop,
            format!("installed ({}), not running", path.display()),
        ),
        None => Check::ok(CheckId::DockerDesktop, "not installed"),
    }
}
