//! `cargo xtask agent-acceptance`: runs wisp-agent in a throwaway `wisp-test-agent-*` distro
//! and checks the acceptance criteria of GH-23 and GH-31 against a real engine.

mod session;

use std::{
    hash::{BuildHasher, Hasher, RandomState},
    path::PathBuf,
    process::Output,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use serde_json::json;
use wisp_agent_proto::{
    AgentConfig, AgentErrorCode, AgentMessage, ApplyMode, ComponentState, DaemonSettings,
    EngineSettings, Event, ExitReason, Frame, FrameKind, Health, HostMessage, Limits,
    PROTOCOL_VERSION, ReclaimMode, Reply, Request, StreamId, TOKEN_LEN, Target, Token,
};

use crate::{
    distro,
    util::workspace_root,
    wsl::{self, TempDistro, User},
};
use session::{AgentSession, Network};

const DISTRO_PREFIX: &str = "wisp-test-agent-";
const GIB: u64 = 1024 * 1024 * 1024;
const MEMORY_MAX: u64 = 2 * GIB;
const READY_TIMEOUT: Duration = Duration::from_secs(120);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_LIMIT: Duration = Duration::from_secs(2);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);
const MIRROR_AT_START: &str = "https://mirror-start.wisp.invalid";
const MIRROR_RELOADED: &str = "https://mirror-reload.wisp.invalid";
const UNKNOWN_KEY: &str = "wisp-acceptance-unknown-option";
const ENGINE_PROCESSES: &str =
    "^(containerd|dockerd|containerd-shim.*|runc|crun|docker-proxy|sleep|hello)$";

#[derive(clap::Args)]
pub struct AgentAcceptanceArgs {
    /// Release architecture. ARM64 outputs default to dist/arm64.
    #[arg(long, value_enum, default_value = "x64")]
    arch: crate::arch::Arch,
    /// Distro tarball from `cargo xtask build-distro` [default: dist/wisp-distro-<version>.tar.gz]
    #[arg(long, value_name = "PATH")]
    tarball: Option<PathBuf>,
    /// Skip the steps that pull images from Docker Hub (hello-world, alpine)
    #[arg(long)]
    offline: bool,
    /// Run the agent in a network namespace of its own, so dockerd's firewall rules and
    /// `ip_forward` do not reach the namespace WSL shares with the user's other distros.
    /// Implies --offline.
    #[arg(long)]
    isolated_network: bool,
}

struct Report {
    rows: Vec<(String, bool, String)>,
}

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        println!("==> {} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        self.rows.push((name.to_owned(), ok, detail));
    }

    fn failed(&self) -> usize {
        self.rows.iter().filter(|(_, ok, _)| !ok).count()
    }
}

pub fn run(args: AgentAcceptanceArgs) -> anyhow::Result<()> {
    let tarball = match args.tarball {
        Some(path) => std::path::absolute(path)?,
        None => distro::default_tarball(args.arch)?,
    };
    if !tarball.is_file() {
        bail!(
            "{} does not exist; run `cargo xtask build-distro` first",
            tarball.display(),
        );
    }
    let stale: Vec<String> = wsl::list_distros()?
        .into_iter()
        .filter(|name| name.starts_with(DISTRO_PREFIX))
        .collect();
    if !stale.is_empty() {
        eprintln!(
            "warning: test distros from earlier runs are still registered: {}",
            stale.join(", "),
        );
    }
    let name = format!("{DISTRO_PREFIX}{}", wsl::random_suffix());
    let work = workspace_root().join(".cache").join("test").join(&name);
    println!("==> import {name} from {}", tarball.display());
    let distro = TempDistro::import(&name, &work, &tarball)?;
    let mut report = Report { rows: Vec::new() };
    let (network, offline) = if args.isolated_network {
        (Network::Isolated, true)
    } else {
        (Network::Shared, args.offline)
    };
    let result = acceptance(distro.name(), network, offline, &mut report);
    drop(distro);

    println!();
    for (name, ok, detail) in &report.rows {
        println!("{:<4} {name:<34} {detail}", if *ok { "ok" } else { "FAIL" });
    }
    result?;
    match report.failed() {
        0 => Ok(()),
        n => bail!("{n} acceptance checks failed"),
    }
}

fn acceptance(
    distro: &str,
    network: Network,
    offline: bool,
    report: &mut Report,
) -> anyhow::Result<()> {
    check_validate_at_start(distro, network, report)?;
    let started = Instant::now();
    let mut agent = AgentSession::start(distro, network)?;
    report.check(
        "hello",
        true,
        format!(
            "agent {} after {} ms, boot_id {}",
            agent.hello.agent_version,
            started.elapsed().as_millis(),
            agent.hello.boot_id.as_deref().unwrap_or("?"),
        ),
    );

    let vsock_port = 0x4000_0000 | (random_u64() as u32 & 0x0fff_ffff);
    let configured = Instant::now();
    agent.send(&config(mirror_settings(MIRROR_AT_START), Some(vsock_port)))?;
    let ready = agent.wait_for(READY_TIMEOUT, |m| match m {
        AgentMessage::Ready(ready) => Some(Ok(ready.clone())),
        AgentMessage::StartFailed { error } => Some(Err(error.clone())),
        _ => None,
    })?;
    let ready = match ready {
        Ok(ready) => ready,
        Err(error) => {
            report.check("engine ready", false, error.to_string());
            return shutdown(&mut agent, distro, report);
        }
    };
    report.check(
        "engine ready",
        ready.health.is_ready(),
        format!(
            "{} ms after config; dockerd {}, containerd {}",
            configured.elapsed().as_millis(),
            ready.health.versions.dockerd.as_deref().unwrap_or("?"),
            ready.health.versions.containerd.as_deref().unwrap_or("?"),
        ),
    );
    report.check(
        "vsock listener",
        ready.vsock_port == Some(vsock_port),
        format!("port {:?}", ready.vsock_port),
    );

    let ps = sh(distro, "docker -H unix:///var/run/docker.sock ps")?;
    report.check(
        "docker ps inside the distro",
        ps.status.success(),
        first_line(&ps),
    );
    check_cgroups(distro, &ready.health, report)?;

    if !offline {
        let hello = Instant::now();
        let run = sh(distro, "docker run --rm hello-world")?;
        report.check(
            "docker run --rm hello-world",
            run.status.success() && stdout(&run).contains("Hello from Docker!"),
            format!(
                "{} in {} ms",
                if run.status.success() {
                    "printed the greeting".to_owned()
                } else {
                    stderr(&run)
                },
                hello.elapsed().as_millis(),
            ),
        );
        check_container_cgroup(distro, "wisp-accept-1", report)?;
    }

    check_requests(&mut agent, distro, report)?;
    check_daemon_settings(&mut agent, distro, report)?;
    check_mux_stream(&mut agent, report)?;
    check_dockerd_restart(&mut agent, distro, report)?;
    if !offline {
        let again = sh(
            distro,
            "docker run -d --name wisp-accept-2 alpine:3 sleep 300",
        )?;
        report.check(
            "container running during shutdown",
            again.status.success(),
            first_line(&again),
        );
    }
    shutdown(&mut agent, distro, report)
}

fn check_cgroups(distro: &str, health: &Health, report: &mut Report) -> anyhow::Result<()> {
    let (Some(containerd), Some(dockerd)) = (health.containerd.pid, health.dockerd.pid) else {
        report.check("engine cgroup", false, "health has no pids");
        return Ok(());
    };
    let script = format!(
        "cat /sys/fs/cgroup/wisp/memory.max /sys/fs/cgroup/wisp/memory.swap.max \
         /proc/{containerd}/oom_score_adj /proc/{dockerd}/oom_score_adj; \
         sed -n 's/^0:://p' /proc/{containerd}/cgroup /proc/{dockerd}/cgroup; \
         cat /sys/fs/cgroup/cgroup.subtree_control; \
         docker info --format '{{{{.CgroupDriver}}}} {{{{.CgroupVersion}}}}'",
    );
    let out = sh(distro, &script)?;
    let lines: Vec<String> = stdout(&out).lines().map(str::to_owned).collect();
    let expected = [
        MEMORY_MAX.to_string(),
        "0".to_owned(),
        "-999".to_owned(),
        "-500".to_owned(),
        "/wisp/engine".to_owned(),
        "/wisp/engine".to_owned(),
    ];
    let ok = out.status.success() && lines.len() >= 8 && lines[..6] == expected;
    report.check(
        "engine cgroup and oom_score_adj",
        ok,
        format!(
            "memory.max {}, swap.max {}, oom containerd {} dockerd {}, cgroups {} {}",
            field(&lines, 0),
            field(&lines, 1),
            field(&lines, 2),
            field(&lines, 3),
            field(&lines, 4),
            field(&lines, 5),
        ),
    );
    report.check(
        "controllers at the distro cgroup root",
        field(&lines, 6).split_whitespace().count() >= 4,
        format!("cgroup.subtree_control = {}", field(&lines, 6)),
    );
    report.check(
        "dockerd cgroup driver",
        field(&lines, 7) == "cgroupfs 2",
        field(&lines, 7),
    );
    Ok(())
}

fn check_container_cgroup(distro: &str, name: &str, report: &mut Report) -> anyhow::Result<()> {
    let run = sh(
        distro,
        &format!("docker run -d --name {name} alpine:3 sleep 300"),
    )?;
    let id = stdout(&run).trim().to_owned();
    if !run.status.success() || id.is_empty() {
        report.check("container cgroup", false, stderr(&run));
        return Ok(());
    }
    let script = format!(
        "pid=$(docker inspect -f '{{{{.State.Pid}}}}' {name}); \
         sed -n 's/^0:://p' /proc/$pid/cgroup; cat /proc/$pid/oom_score_adj; \
         test -d /sys/fs/cgroup/wisp/containers/{id} && echo present; \
         docker rm -f {name} >/dev/null",
    );
    let out = sh(distro, &script)?;
    let lines: Vec<String> = stdout(&out).lines().map(str::to_owned).collect();
    report.check(
        "container cgroup and oom_score_adj",
        lines.len() == 3 && lines[1] == "0" && lines[2] == "present",
        format!(
            "/proc/<pid>/cgroup {}, oom_score_adj {}, /sys/fs/cgroup/wisp/containers/<id> {}",
            field(&lines, 0),
            field(&lines, 1),
            field(&lines, 2),
        ),
    );
    Ok(())
}

fn check_requests(
    agent: &mut AgentSession,
    distro: &str,
    report: &mut Report,
) -> anyhow::Result<()> {
    match agent.request(Request::Stats, REQUEST_TIMEOUT)? {
        Ok(Reply::Stats(stats)) => report.check(
            "stats",
            stats.memory.max == Some(MEMORY_MAX),
            format!(
                "memory.current {} MiB (anon {}, file {}), max {:?}, cpu {} ms, disk free {} MiB",
                stats.memory.current >> 20,
                stats.memory.anon >> 20,
                stats.memory.file >> 20,
                stats.memory.max,
                stats.cpu.usage_usec / 1000,
                stats.disk.map_or(0, |d| d.available_bytes >> 20),
            ),
        ),
        other => report.check("stats", false, format!("{other:?}")),
    }
    match agent.request(Request::Reclaim(ReclaimMode::Light), REQUEST_TIMEOUT)? {
        Ok(Reply::Reclaim(reclaim)) => report.check(
            "reclaim light",
            !reclaim.compacted,
            format!(
                "asked for {} MiB, memory.current {} -> {} MiB",
                reclaim.requested_bytes >> 20,
                reclaim.memory_before >> 20,
                reclaim.memory_after >> 20,
            ),
        ),
        other => report.check("reclaim light", false, format!("{other:?}")),
    }
    let limits = Limits {
        memory_max: Some(MEMORY_MAX),
        swap_max: Some(0),
        memory_high: None,
        cpus: Some(2.0),
    };
    let applied = agent.request(Request::ApplyLimits(limits), REQUEST_TIMEOUT)?;
    let cpu_max = sh(distro, "cat /sys/fs/cgroup/wisp/cpu.max")?;
    report.check(
        "apply_limits",
        applied == Ok(Reply::Ok) && stdout(&cpu_max).trim() == "200000 100000",
        format!("cpu.max = {}", stdout(&cpu_max).trim()),
    );
    let rejected = agent.request(
        Request::ApplyLimits(Limits {
            memory_high: Some(GIB),
            ..limits
        }),
        REQUEST_TIMEOUT,
    )?;
    report.check(
        "apply_limits rejects memory_high without swap",
        matches!(&rejected, Err(e) if e.code == AgentErrorCode::InvalidArgument),
        format!("{rejected:?}"),
    );
    Ok(())
}

fn config(daemon: DaemonSettings, vsock_port: Option<u32>) -> HostMessage {
    HostMessage::Config(Box::new(AgentConfig {
        protocol_version: PROTOCOL_VERSION,
        watch_network: false,
        token: random_token(),
        vsock_port,
        engine: EngineSettings {
            daemon,
            limits: Limits {
                memory_max: Some(MEMORY_MAX),
                swap_max: Some(0),
                memory_high: None,
                cpus: None,
            },
            host_gateway: None,
        },
    }))
}

fn unknown_key(mut settings: DaemonSettings) -> DaemonSettings {
    settings.extra.insert(UNKNOWN_KEY.to_owned(), json!(true));
    settings
}

/// GH-31: settings dockerd rejects never reach the engine; the start fails with dockerd's
/// own message.
fn check_validate_at_start(
    distro: &str,
    network: Network,
    report: &mut Report,
) -> anyhow::Result<()> {
    let mut agent = AgentSession::start(distro, network)?;
    agent.send(&config(unknown_key(mirror_settings(MIRROR_AT_START)), None))?;
    let outcome = agent.wait_for(READY_TIMEOUT, |m| match m {
        AgentMessage::Ready(_) => Some(Ok(())),
        AgentMessage::StartFailed { error } => Some(Err(error.clone())),
        _ => None,
    })?;
    let file = sh(distro, "cat /etc/docker/daemon.json")?;
    report.check(
        "dockerd --validate rejects a start",
        matches!(&outcome, Err(e) if e.code == AgentErrorCode::InvalidArgument
            && e.message.contains(UNKNOWN_KEY))
            && !stdout(&file).contains(UNKNOWN_KEY),
        format!("{outcome:?}"),
    );
    let stopped = agent.request(
        Request::Shutdown {
            timeout: SHUTDOWN_TIMEOUT,
        },
        REQUEST_TIMEOUT,
    )?;
    let exited = agent.wait_exit(Duration::from_secs(30))?;
    if stopped.is_err() || !exited.success() {
        bail!("the agent of the rejected start did not stop cleanly: {stopped:?}, {exited}");
    }
    Ok(())
}

fn mirror_settings(mirror: &str) -> DaemonSettings {
    DaemonSettings {
        registry_mirrors: Some(vec![mirror.to_owned()]),
        ..DaemonSettings::default()
    }
}

fn registry_mirrors(distro: &str) -> anyhow::Result<String> {
    let out = sh(
        distro,
        "docker info --format '{{json .RegistryConfig.Mirrors}}'",
    )?;
    Ok(stdout(&out).trim().to_owned())
}

fn check_daemon_settings(
    agent: &mut AgentSession,
    distro: &str,
    report: &mut Report,
) -> anyhow::Result<()> {
    let mirrors = registry_mirrors(distro)?;
    report.check(
        "registry-mirrors from config",
        mirrors.contains("mirror-start.wisp.invalid"),
        format!("docker info mirrors {mirrors}"),
    );

    let reload = agent.request(
        Request::ApplyDaemon(Box::new(mirror_settings(MIRROR_RELOADED))),
        REQUEST_TIMEOUT,
    )?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut mirrors = registry_mirrors(distro)?;
    while !mirrors.contains("mirror-reload.wisp.invalid") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        mirrors = registry_mirrors(distro)?;
    }
    report.check(
        "apply_daemon reloads registry-mirrors",
        matches!(&reload, Ok(Reply::Daemon(c)) if c.mode == ApplyMode::Reload)
            && mirrors.contains("mirror-reload.wisp.invalid"),
        format!("{reload:?}, docker info mirrors {mirrors}"),
    );

    let restart = agent.request(
        Request::ApplyDaemon(Box::new(DaemonSettings {
            log_driver: Some("json-file".to_owned()),
            ..mirror_settings(MIRROR_RELOADED)
        })),
        REQUEST_TIMEOUT,
    )?;
    report.check(
        "apply_daemon asks for a restart for log-driver",
        matches!(&restart, Ok(Reply::Daemon(c)) if c.mode == ApplyMode::Restart),
        format!("{restart:?}"),
    );

    let mut hosts = mirror_settings(MIRROR_RELOADED);
    hosts
        .extra
        .insert("hosts".to_owned(), json!(["tcp://0.0.0.0:2375"]));
    let rejected = agent.request(Request::ApplyDaemon(Box::new(hosts)), REQUEST_TIMEOUT)?;
    report.check(
        "apply_daemon rejects hosts",
        matches!(&rejected, Err(e) if e.code == AgentErrorCode::InvalidArgument),
        format!("{rejected:?}"),
    );

    let snapshot = "cd /etc/docker && sha256sum daemon.json .daemon.json.checked && ls -1A";
    let before = sh(distro, snapshot)?;
    let unknown = agent.request(
        Request::ApplyDaemon(Box::new(unknown_key(mirror_settings(MIRROR_RELOADED)))),
        REQUEST_TIMEOUT,
    )?;
    report.check(
        "dockerd --validate rejects an unknown key",
        matches!(&unknown, Err(e) if e.code == AgentErrorCode::InvalidArgument
            && e.message.contains(UNKNOWN_KEY)),
        format!("{unknown:?}"),
    );
    let mut attempts = mirror_settings(MIRROR_RELOADED);
    attempts
        .extra
        .insert("max-download-attempts".to_owned(), json!(-1));
    let invalid = agent.request(Request::ApplyDaemon(Box::new(attempts)), REQUEST_TIMEOUT)?;
    let after = sh(distro, snapshot)?;
    let unchanged = before.status.success()
        && after.status.success()
        && daemon_files_unchanged(&stdout(&before), &stdout(&after));
    let mirrors = registry_mirrors(distro)?;
    report.check(
        "dockerd --validate rejects a reloadable value",
        matches!(&invalid, Err(e) if e.code == AgentErrorCode::InvalidArgument
            && e.message.contains("max download attempts"))
            && unchanged
            && mirrors.contains("mirror-reload.wisp.invalid"),
        format!(
            "{invalid:?}, config and cache unchanged {unchanged}, /etc/docker files [{}], mirrors {mirrors}",
            stdout(&after)
                .lines()
                .skip(2)
                .collect::<Vec<_>>()
                .join(" "),
        ),
    );
    Ok(())
}

fn daemon_files_unchanged(before: &str, after: &str) -> bool {
    let mut files: Vec<_> = after.lines().skip(2).collect();
    files.sort_unstable();
    before == after && files == [".daemon.json.checked", "daemon.json"]
}

fn check_mux_stream(agent: &mut AgentSession, report: &mut Report) -> anyhow::Result<()> {
    let id = StreamId(1);
    let started = Instant::now();
    agent.send_frame(&Frame::open(id, Target::Docker))?;
    agent.send_frame(&Frame::data(
        id,
        b"GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n".to_vec(),
    ))?;
    agent.send_frame(&Frame::fin(id))?;
    let mut response = Vec::new();
    let outcome = loop {
        let frame = agent.stream_frame(REQUEST_TIMEOUT)?;
        if frame.stream != id {
            continue;
        }
        match frame.kind {
            FrameKind::Data => response.extend_from_slice(&frame.payload),
            FrameKind::Fin => break "fin".to_owned(),
            FrameKind::Rst => break format!("rst {:?}", frame.reset()?),
            _ => {}
        }
    };
    let text = String::from_utf8_lossy(&response);
    report.check(
        "stdio mux stream to docker.sock",
        outcome == "fin" && text.starts_with("HTTP/1.1 200") && text.ends_with("OK"),
        format!(
            "{} in {} ms, {} bytes, {outcome}",
            text.lines().next().unwrap_or_default(),
            started.elapsed().as_millis(),
            response.len(),
        ),
    );
    Ok(())
}

fn check_dockerd_restart(
    agent: &mut AgentSession,
    distro: &str,
    report: &mut Report,
) -> anyhow::Result<()> {
    let Ok(Reply::Health(health)) = agent.request(Request::Health, REQUEST_TIMEOUT)? else {
        bail!("health request failed");
    };
    let old = health.dockerd.pid.context("dockerd has no pid")?;
    let killed = Instant::now();
    let kill = sh(distro, &format!("kill -9 {old}"))?;
    if !kill.status.success() {
        report.check("dockerd restart", false, stderr(&kill));
        return Ok(());
    }
    let respawned = agent.wait_for(Duration::from_secs(10), |m| match m {
        AgentMessage::Event(Event::Health(h)) if h.dockerd.pid.is_some_and(|p| p != old) => {
            Some(killed.elapsed())
        }
        _ => None,
    })?;
    let running = agent.wait_for(Duration::from_secs(60), |m| match m {
        AgentMessage::Event(Event::Health(h))
            if h.dockerd.state == ComponentState::Running
                && h.dockerd.pid.is_some_and(|p| p != old) =>
        {
            Some((killed.elapsed(), h.dockerd.restarts))
        }
        _ => None,
    })?;
    report.check(
        "dockerd restarted after kill -9",
        respawned <= RESTART_LIMIT,
        format!(
            "new process after {} ms (limit {} ms), API ready after {} ms, restarts {}",
            respawned.as_millis(),
            RESTART_LIMIT.as_millis(),
            running.0.as_millis(),
            running.1,
        ),
    );
    let ps = sh(distro, "docker ps")?;
    report.check(
        "docker ps after the restart",
        ps.status.success(),
        first_line(&ps),
    );
    Ok(())
}

fn shutdown(agent: &mut AgentSession, distro: &str, report: &mut Report) -> anyhow::Result<()> {
    let started = Instant::now();
    let reply = agent.request(
        Request::Shutdown {
            timeout: SHUTDOWN_TIMEOUT,
        },
        REQUEST_TIMEOUT,
    )?;
    let exiting = agent.wait_for(Duration::from_secs(90), |m| match m {
        AgentMessage::Exiting(exit) => Some(exit.reason),
        _ => None,
    })?;
    let status = agent.wait_exit(Duration::from_secs(10))?;
    report.check(
        "shutdown",
        reply == Ok(Reply::Ok) && exiting == ExitReason::Shutdown && status.success(),
        format!(
            "exiting {exiting:?}, wsl.exe {status}, {} ms",
            started.elapsed().as_millis(),
        ),
    );
    let stopped = agent.history.iter().rev().find_map(|(_, m)| match m {
        AgentMessage::Event(Event::Health(h)) => Some(h.clone()),
        _ => None,
    });
    report.check(
        "final health",
        stopped.as_ref().is_some_and(|h| {
            h.dockerd.state == ComponentState::Stopped
                && h.containerd.state == ComponentState::Stopped
        }),
        stopped.map_or_else(
            || "no health event".to_owned(),
            |h| {
                format!(
                    "dockerd {:?} ({}), containerd {:?} ({})",
                    h.dockerd.state,
                    h.dockerd.last_exit.unwrap_or_default(),
                    h.containerd.state,
                    h.containerd.last_exit.unwrap_or_default(),
                )
            },
        ),
    );

    let leftovers = sh(
        distro,
        &format!(
            "ps -o pid,comm | awk '$2 ~ /{ENGINE_PROCESSES}/'; \
             test -e /sys/fs/cgroup/wisp && echo 'cgroup /wisp is left'; \
             echo \"subtree_control: $(cat /sys/fs/cgroup/cgroup.subtree_control)\"",
        ),
    )?;
    let text = stdout(&leftovers);
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with("subtree_control:"))
        .collect();
    report.check(
        "no engine processes or cgroups left",
        leftovers.status.success() && problems.is_empty(),
        if problems.is_empty() {
            format!("none; {}", text.lines().last().unwrap_or_default(),)
        } else {
            problems.join("; ")
        },
    );
    let terminated = Instant::now();
    let result = wsl::terminate(distro);
    report.check(
        "wsl --terminate",
        result.is_ok(),
        match result {
            Ok(()) => format!("{} ms", terminated.elapsed().as_millis()),
            Err(e) => e.to_string(),
        },
    );
    Ok(())
}

fn sh(distro: &str, script: &str) -> anyhow::Result<Output> {
    let mut command = wsl::exec(distro, User::Root, "/bin/sh", &["-c", script])?;
    command
        .output()
        .with_context(|| format!("cannot run `{script}` in {distro}"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

fn first_line(output: &Output) -> String {
    if output.status.success() {
        stdout(output).lines().next().unwrap_or_default().to_owned()
    } else {
        stderr(output)
    }
}

fn field(lines: &[String], index: usize) -> &str {
    lines.get(index).map_or("?", String::as_str)
}

fn random_u64() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(Instant::now().elapsed().as_nanos());
    hasher.finish()
}

fn random_token() -> Token {
    let mut bytes = [0; TOKEN_LEN];
    for chunk in bytes.chunks_mut(8) {
        chunk.copy_from_slice(&random_u64().to_le_bytes());
    }
    Token::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejection_preserves_the_config_and_validation_cache_without_leaving_a_candidate() {
        let valid =
            "abc  daemon.json\ndef  .daemon.json.checked\n.daemon.json.checked\ndaemon.json\n";
        assert!(daemon_files_unchanged(valid, valid));
        for key in ["abc", "def"] {
            assert!(!daemon_files_unchanged(
                valid,
                &valid.replace(key, "changed")
            ));
        }
        let dirty = format!("{valid}.daemon.json.candidate\n");
        assert!(!daemon_files_unchanged(valid, &dirty));
        assert!(!daemon_files_unchanged(&dirty, &dirty));
        assert!(!daemon_files_unchanged("", ""));
    }
}
