//! `cargo xtask bench` (GH-42): memory, CPU, disk and start time of Wisp and of Docker Desktop
//! in the scenarios of ADR-009, sampled once a second.

mod desktop;
mod docker;
mod parse;
mod report;
mod sampler;
mod stats;
mod wisp;
mod workload;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, ensure};
use clap::{Args, ValueEnum};
use wisp_platform::vm_memory::{ProcessEntry, list_processes};

use self::{
    docker::{SHORT, checked, run_limited},
    report::{Durations, Load, Machine, Report, ScenarioRun, markdown, summarize},
    sampler::Sampler,
    stats::Window,
    workload::{PREFIX, Workloads},
};
use crate::{util::workspace_root, wsl};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

const BUILD_TOOLS: [&str; 3] = ["cargo.exe", "rustc.exe", "link.exe"];
const BUILD_POLL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Target {
    Wisp,
    DockerDesktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scenarios {
    All,
    /// Only the idle and the engine-running scenarios (Wisp)
    EngineIdle,
}

#[derive(Debug, Args)]
pub struct BenchArgs {
    /// The product to measure
    #[arg(long, value_enum)]
    target: Target,
    /// The scenarios to run
    #[arg(long, value_enum, default_value_t = Scenarios::All)]
    scenario: Scenarios,
    /// Runs of each scenario; the report gives the median run
    #[arg(long, default_value_t = 3)]
    runs: usize,
    /// Seconds of the idle scenario
    #[arg(long, default_value_t = 60)]
    idle: u64,
    /// Seconds the engine runs without containers
    #[arg(long, default_value_t = 300)]
    engine: u64,
    /// Seconds the compose stack runs
    #[arg(long, default_value_t = 600)]
    compose: u64,
    /// Seconds of idle after the large build
    #[arg(long, default_value_t = 300)]
    build_idle: u64,
    /// Seconds the GUI stays open on the dashboard
    #[arg(long, default_value_t = 60)]
    gui: u64,
    /// Seconds at the end of the engine and build-idle scenarios that make up their result
    #[arg(long, default_value_t = 60)]
    tail: u64,
    /// Warm starts per run
    #[arg(long, default_value_t = 5)]
    warm_starts: usize,
    /// Minutes to wait for other cargo, rustc and link processes to finish before measuring
    #[arg(long, default_value_t = 90)]
    wait_minutes: u64,
    /// Directory with bin/docker.exe and cli-plugins/ [default: dist]
    #[arg(long)]
    dist: Option<PathBuf>,
    /// Distro tarball for Wisp [default: dist/wisp-distro-<version>.tar.gz]
    #[arg(long)]
    tarball: Option<PathBuf>,
    /// Directory with release wispd.exe, wisp.exe and wisp-gui.exe [default: target/release]
    #[arg(long)]
    bin: Option<PathBuf>,
    /// Docker Desktop's engine pipe
    #[arg(long, default_value = "dockerDesktopLinuxEngine")]
    desktop_pipe: String,
}

pub struct Paths {
    pub dist: PathBuf,
    pub tarball: PathBuf,
    pub bin: PathBuf,
}

pub struct Clock<'a> {
    sampler: &'a Sampler,
    pub durations: Durations,
    pub warm_starts: usize,
}

impl Clock<'_> {
    pub fn pause(&self, length: Duration) -> anyhow::Result<()> {
        let until = Instant::now() + length;
        while Instant::now() < until {
            ensure!(!INTERRUPTED.load(Ordering::SeqCst), "interrupted");
            thread::sleep((until - Instant::now()).min(Duration::from_millis(200)));
        }
        Ok(())
    }

    pub fn window(&self, settle: Duration, seconds: u64) -> anyhow::Result<Window> {
        self.pause(settle)?;
        let from = self.sampler.elapsed();
        self.pause(Duration::from_secs(seconds))?;
        Ok(Window::of(
            &self.sampler.between(from, self.sampler.elapsed()),
        ))
    }

    /// Waits `total` seconds and returns the last `tail` of them.
    pub fn tail(&self, total: u64, tail: u64) -> anyhow::Result<Window> {
        let tail = tail.min(total);
        self.window(Duration::from_secs(total - tail), tail)
    }
}

/// Build processes that are not this run's own `cargo xtask` chain.
pub fn foreign_builds(entries: &[ProcessEntry], own_pid: u32) -> Vec<String> {
    let mut ancestors = HashSet::new();
    let mut current = own_pid;
    while ancestors.insert(current) {
        match entries.iter().find(|e| e.pid == current) {
            Some(entry) if entry.parent_pid != 0 => current = entry.parent_pid,
            _ => break,
        }
    }
    entries
        .iter()
        .filter(|e| !ancestors.contains(&e.pid))
        .filter(|e| BUILD_TOOLS.iter().any(|t| t.eq_ignore_ascii_case(&e.exe)))
        .map(|e| format!("{} ({})", e.exe, e.pid))
        .collect()
}

fn wait_for_quiet_builds(limit: Duration) -> anyhow::Result<Load> {
    let started = Instant::now();
    loop {
        let busy = foreign_builds(&list_processes()?, std::process::id());
        if busy.is_empty() || started.elapsed() >= limit {
            return Ok(Load {
                waited_seconds: started.elapsed().as_secs(),
                still_running: busy,
            });
        }
        println!(
            "==> waiting for {} build process(es) to finish ({}s so far)",
            busy.len(),
            started.elapsed().as_secs(),
        );
        let until = Instant::now() + BUILD_POLL;
        while Instant::now() < until {
            ensure!(!INTERRUPTED.load(Ordering::SeqCst), "interrupted");
            thread::sleep(Duration::from_millis(500));
        }
    }
}

fn powershell(script: &str) -> anyhow::Result<String> {
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    checked("powershell", run_limited(cmd, SHORT)?)
}

fn machine() -> anyhow::Result<Machine> {
    let facts = powershell(
        "$c = Get-CimInstance Win32_Processor | Select-Object -First 1; \
         $m = Get-CimInstance Win32_ComputerSystem; \
         $o = Get-CimInstance Win32_OperatingSystem; \
         $c.Name.Trim(); $m.TotalPhysicalMemory; \"$($o.Caption) $($o.Version)\"",
    )?;
    let mut lines = facts.lines().map(str::trim);
    let cpu = lines.next().unwrap_or_default().to_owned();
    let memory: f64 = lines
        .next()
        .unwrap_or_default()
        .parse()
        .context("cannot read the installed memory")?;
    let os = lines.next().unwrap_or_default().to_owned();
    let mut version = wsl::command();
    version.arg("--version");
    let wsl = wisp_platform::wsl::decode_output(&run_limited(version, SHORT)?.stdout)
        .lines()
        .filter(|l| l.starts_with("WSL") || l.starts_with("Kernel"))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(", ");
    let docker_desktop = powershell(
        "(Get-Item \"$env:ProgramFiles\\Docker\\Docker\\Docker Desktop.exe\").VersionInfo.ProductVersion",
    )
    .ok()
    .map(|v| v.trim().to_owned())
    .filter(|v| !v.is_empty());
    Ok(Machine {
        cpu,
        logical_processors: thread::available_parallelism().map_or(1, usize::from),
        memory_gib: memory / f64::from(1u32 << 30),
        os,
        wsl,
        docker_desktop,
        engine: None,
    })
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!("warning: could not delete {}: {err}", self.0.display());
        }
    }
}

fn paths(args: &BenchArgs) -> anyhow::Result<Paths> {
    let root = workspace_root();
    let dist = args.dist.clone().unwrap_or_else(|| root.join("dist"));
    let tarball = match &args.tarball {
        Some(path) => path.clone(),
        None => crate::distro::default_tarball(crate::arch::Arch::X64)?,
    };
    let bin = args
        .bin
        .clone()
        .unwrap_or_else(|| root.join("target").join("release"));
    for file in [
        dist.join("bin").join("docker.exe"),
        dist.join("cli-plugins").join("docker-compose.exe"),
        dist.join("cli-plugins").join("docker-buildx.exe"),
    ] {
        ensure!(
            file.is_file(),
            "missing {} (cargo xtask fetch-cli)",
            file.display(),
        );
    }
    if args.target == Target::Wisp {
        ensure!(
            tarball.is_file(),
            "missing {} (cargo xtask build-distro)",
            tarball.display(),
        );
    }
    Ok(Paths { dist, tarball, bin })
}

struct Measured {
    runs: Vec<ScenarioRun>,
    engine: String,
    first_start_seconds: Option<f64>,
    notes: Vec<String>,
}

fn measure_wisp(
    paths: &Paths,
    sampler: &Sampler,
    clock: &Clock,
    workloads: &Workloads,
    suffix: &str,
    runs: usize,
    scenarios: Scenarios,
) -> anyhow::Result<Measured> {
    let mut session = wisp::WispSession::start(paths, suffix)?;
    let prepared = wisp::prepare(&mut session, sampler, workloads)?;
    let mut all = Vec::new();
    for run in 1..=runs {
        all.extend(wisp::run_once(
            &mut session,
            sampler,
            clock,
            workloads,
            run,
            scenarios,
        )?);
    }
    Ok(Measured {
        runs: all,
        engine: prepared.engine,
        first_start_seconds: Some(prepared.first_start_seconds),
        notes: prepared.notes,
    })
}

fn measure_desktop(
    paths: &Paths,
    pipe: &str,
    scratch: &Path,
    sampler: &Sampler,
    clock: &Clock,
    workloads: &Workloads,
    runs: usize,
) -> anyhow::Result<Measured> {
    let mut session = desktop::DesktopSession::open(paths, pipe, scratch)?;
    let result = (|| {
        let prepared = session.prepare(sampler, workloads)?;
        let mut all = Vec::new();
        for run in 1..=runs {
            all.extend(session.run_once(sampler, clock, workloads, run)?);
        }
        anyhow::Ok(Measured {
            runs: all,
            engine: prepared.engine,
            first_start_seconds: None,
            notes: prepared.notes,
        })
    })();
    let cleaned = session.clean(workloads);
    let measured = result?;
    cleaned.context("cleaning up Docker Desktop's engine")?;
    Ok(measured)
}

pub fn run(args: BenchArgs) -> anyhow::Result<()> {
    ensure!(cfg!(windows), "bench requires Windows and WSL 2");
    ensure!(args.runs > 0, "--runs must be at least 1");
    ensure!(
        args.target == Target::Wisp || args.scenario == Scenarios::All,
        "--scenario engine-idle needs --target wisp",
    );
    ctrlc::set_handler(|| {
        if !INTERRUPTED.swap(true, Ordering::SeqCst) {
            eprintln!("\ninterrupted, cleaning up");
        }
    })
    .context("cannot install the Ctrl+C handler")?;
    let paths = paths(&args)?;
    let load = wait_for_quiet_builds(Duration::from_secs(args.wait_minutes * 60))?;
    if !load.still_running.is_empty() {
        println!(
            "==> measuring with other builds running: {:?}",
            load.still_running,
        );
    }
    let mut machine = machine()?;
    let suffix = format!("{}{}", wsl::random_suffix(), wsl::random_suffix());
    let scratch = Scratch(std::env::temp_dir().join(format!("{PREFIX}{suffix}")));
    std::fs::create_dir(&scratch.0)?;
    let workloads = Workloads::new(&scratch.0, &format!("{PREFIX}{suffix}"))?;
    let durations = Durations {
        idle: args.idle,
        engine: args.engine,
        compose: args.compose,
        build_idle: args.build_idle,
        gui: args.gui,
        tail: args.tail,
    };
    let started_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let sampler = Sampler::start();
    let clock = Clock {
        sampler: &sampler,
        durations,
        warm_starts: args.warm_starts,
    };
    let measured = match args.target {
        Target::Wisp => measure_wisp(
            &paths,
            &sampler,
            &clock,
            &workloads,
            &suffix,
            args.runs,
            args.scenario,
        ),
        Target::DockerDesktop => measure_desktop(
            &paths,
            &args.desktop_pipe,
            &scratch.0,
            &sampler,
            &clock,
            &workloads,
            args.runs,
        ),
    }?;
    let unreadable_processes = sampler.unreadable();
    drop(sampler);
    machine.engine = Some(measured.engine);
    let target = match args.target {
        Target::Wisp => "wisp",
        Target::DockerDesktop => "docker-desktop",
    };
    let summary = summarize(&measured.runs);
    let table = markdown(&summary);
    let report = Report {
        target: target.to_owned(),
        started_unix,
        machine,
        load,
        durations,
        first_start_seconds: measured.first_start_seconds,
        summary,
        runs: measured.runs,
        notes: measured.notes,
        unreadable_processes,
    };
    let out = workspace_root().join("target").join("bench");
    std::fs::create_dir_all(&out)?;
    let base = out.join(format!("{target}-{started_unix}"));
    std::fs::write(
        base.with_extension("json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    std::fs::write(base.with_extension("md"), &table)?;
    println!("\n{table}");
    println!("==> wrote {}.json and .md", base.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, parent_pid: u32, exe: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent_pid,
            exe: exe.to_owned(),
        }
    }

    #[test]
    fn the_own_cargo_does_not_count_as_a_foreign_build() {
        let entries = [
            entry(1, 0, "explorer.exe"),
            entry(10, 1, "cargo.exe"),
            entry(11, 10, "xtask.exe"),
            entry(20, 1, "cargo.exe"),
            entry(21, 20, "rustc.exe"),
            entry(30, 1, "LINK.EXE"),
        ];
        assert_eq!(
            foreign_builds(&entries, 11),
            vec![
                "cargo.exe (20)".to_owned(),
                "rustc.exe (21)".to_owned(),
                "LINK.EXE (30)".to_owned(),
            ],
        );
        assert!(foreign_builds(&entries[..3], 11).is_empty());
    }

    #[test]
    fn a_parent_cycle_ends_the_ancestor_walk() {
        let entries = [entry(5, 6, "xtask.exe"), entry(6, 5, "cargo.exe")];
        assert!(foreign_builds(&entries, 5).is_empty());
    }
}
