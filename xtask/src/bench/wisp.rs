//! The Wisp target: a release wispd with its own WISP_HOME, pipes and disposable distro.

use std::{
    fs::File,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use wisp_platform::vm_memory::ProcessHandle;

use super::{
    Clock, Paths, Scenarios,
    docker::{Docker, SHORT, checked, run_limited},
    parse::{self, DistroState},
    report::{Extras, Scenario, ScenarioRun},
    sampler::{CgroupReader, Sampler, Selection},
    stats::Window,
    workload::Workloads,
};
use crate::wsl;

const MIB: f64 = 1024.0 * 1024.0;
const CONFIG: &str = "[general]\nstart_at_login = false\n\
    [engine]\nstart_at_login = false\nlazy_start = true\nidle_timeout = \"0\"\n";
const ENGINE_START: Duration = Duration::from_secs(600);
const CLI_RUNS: usize = 5;

pub struct WispSession {
    name: String,
    endpoint: String,
    temp: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    tarball: PathBuf,
    pub docker: Docker,
    wispd: Option<Child>,
    reader: Option<CgroupReader>,
}

impl WispSession {
    pub fn start(paths: &Paths, suffix: &str) -> anyhow::Result<Self> {
        let name = format!("wisp-test-bench-{suffix}");
        ensure!(wsl::is_disposable(&name));
        ensure!(
            !wsl::list_distros()?
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&name)),
            "{name} already exists",
        );
        for exe in ["wispd.exe", "wisp.exe", "wisp-gui.exe"] {
            ensure!(
                paths.bin.join(exe).is_file(),
                "missing {} (cargo build --release -p wispd -p wisp-cli -p wisp-gui)",
                paths.bin.join(exe).display(),
            );
        }
        let temp = std::env::temp_dir().join(&name);
        std::fs::create_dir(&temp).with_context(|| format!("cannot create {}", temp.display()))?;
        let home = temp.join("home");
        std::fs::create_dir_all(home.join("config"))?;
        std::fs::write(home.join("config").join("config.toml"), CONFIG)?;
        let docker = Docker::new(&paths.dist, &name, temp.join("docker-config"))?;
        let mut session = Self {
            endpoint: format!("wisp-test-bench-ipc-{suffix}"),
            name,
            home,
            bin: paths.bin.clone(),
            tarball: paths.tarball.clone(),
            docker,
            temp,
            wispd: None,
            reader: None,
        };
        let log = File::create(session.temp.join("wispd.log"))?;
        let mut wispd = Command::new(session.bin.join("wispd.exe"));
        session.environment(&mut wispd);
        session.wispd = Some(
            wispd
                .env("WISP_DISTRO_BUNDLE", &session.tarball)
                .env("WISP_LOG", "info")
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .spawn()
                .context("cannot start wispd")?,
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while !parse::daemon_running(&session.status_json().unwrap_or_default()) {
            ensure!(Instant::now() < deadline, "wispd did not come up");
            thread::sleep(Duration::from_millis(250));
        }
        Ok(session)
    }

    fn environment(&self, cmd: &mut Command) {
        cmd.env("WISP_HOME", &self.home)
            .env("WISP_IPC_ENDPOINT", &self.endpoint)
            .env("WISP_DOCKER_PIPE", &self.name)
            .env("WISP_DISTRO", &self.name)
            .env("DOCKER_CONFIG", self.docker.config())
            .env_remove("WISP_CONTEXT");
    }

    pub fn wispd_pid(&self) -> Option<u32> {
        self.wispd.as_ref().map(Child::id)
    }

    pub fn distro(&self) -> &str {
        &self.name
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.bin.join("wisp.exe"));
        cmd.args(args);
        self.environment(&mut cmd);
        cmd
    }

    fn wisp(&self, args: &[&str], limit: Duration) -> anyhow::Result<String> {
        checked(
            &format!("wisp {}", args.join(" ")),
            run_limited(self.cli(args), limit)?,
        )
    }

    fn status_json(&self) -> anyhow::Result<String> {
        self.wisp(&["status", "--json"], SHORT)
    }

    pub fn engine_status(&self) -> Option<String> {
        parse::engine_status(&self.status_json().ok()?)
    }

    pub fn distro_state(&self) -> anyhow::Result<Option<DistroState>> {
        let mut cmd = wsl::command();
        cmd.args(["--list", "--verbose"]);
        let output = run_limited(cmd, SHORT)?;
        let text = wisp_platform::wsl::decode_output(&output.stdout);
        Ok(parse::distro_state(&text, &self.name))
    }

    pub fn vhdx(&self) -> Option<PathBuf> {
        find_vhdx(&self.home.join("data"))
    }

    pub fn start_engine(&mut self, sampler: &Sampler) -> anyhow::Result<Duration> {
        let started = Instant::now();
        self.wisp(&["start"], ENGINE_START)?;
        let elapsed = started.elapsed();
        ensure!(
            self.engine_status().as_deref() == Some("running"),
            "the engine is not running after `wisp start`",
        );
        self.attach_reader(sampler)?;
        Ok(elapsed)
    }

    pub fn attach_reader(&mut self, sampler: &Sampler) -> anyhow::Result<()> {
        if self.reader.is_none() {
            self.reader = Some(CgroupReader::start(sampler, &self.name)?);
        }
        Ok(())
    }

    pub fn detach_reader(&mut self) {
        self.reader = None;
    }

    pub fn stop_engine(&mut self) -> anyhow::Result<()> {
        self.detach_reader();
        self.wisp(&["stop"], SHORT)?;
        self.wait_for_stopped_distro(Duration::from_secs(60))
            .map(drop)
            .context("the distro still runs after `wisp stop`")
    }

    /// Polls `wsl --list --verbose` until the distro stops; `None` after `limit`.
    pub fn wait_for_stopped_distro(&self, limit: Duration) -> anyhow::Result<Duration> {
        let started = Instant::now();
        loop {
            if self.distro_state()? != Some(DistroState::Running) {
                return Ok(started.elapsed());
            }
            if started.elapsed() > limit {
                bail!("the distro still runs after {limit:?}");
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    pub fn set_idle_timeout(&self, value: &str) -> anyhow::Result<()> {
        self.wisp(&["config", "set", "engine.idle_timeout", value], SHORT)
            .map(drop)
    }

    pub fn launch_gui(&self) -> anyhow::Result<Child> {
        let mut cmd = Command::new(self.bin.join("wisp-gui.exe"));
        self.environment(&mut cmd);
        cmd.args(["--no-start-daemon", "--page", "dashboard"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start wisp-gui")
    }

    /// The highest private and peak working set of one `wisp status --json`, read every few
    /// milliseconds while it runs.
    pub fn cli_footprint(&self) -> anyhow::Result<(u64, u64)> {
        let mut child = self
            .cli(&["status", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start wisp")?;
        let process = ProcessHandle::open(child.id()).ok();
        let (mut private, mut peak) = (0, 0);
        let deadline = Instant::now() + SHORT;
        loop {
            if let Some(memory) = process.as_ref().and_then(|p| p.memory().ok()) {
                private = private.max(memory.private_working_set);
                peak = peak.max(memory.peak_working_set);
            }
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "wisp status --json failed");
                break;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                bail!("wisp status --json did not finish");
            }
            thread::sleep(Duration::from_millis(2));
        }
        ensure!(private > 0, "could not read the CLI's memory");
        Ok((private, peak))
    }

    fn shutdown(&mut self) {
        self.detach_reader();
        if let Some(mut wispd) = self.wispd.take() {
            let _ = self.wisp(&["shutdown"], SHORT);
            let deadline = Instant::now() + Duration::from_secs(30);
            while matches!(wispd.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(250));
            }
            let _ = wispd.kill();
            let _ = wispd.wait();
        }
    }
}

impl Drop for WispSession {
    fn drop(&mut self) {
        self.shutdown();
        let registered = wsl::list_distros()
            .map(|names| names.iter().any(|n| n.eq_ignore_ascii_case(&self.name)))
            .unwrap_or(true);
        if registered {
            match wsl::unregister(&self.name) {
                Ok(()) => println!("==> unregistered {}", self.name),
                Err(err) => eprintln!(
                    "error: could not unregister {}: {err:#}\n       run `wsl --unregister {}` by hand",
                    self.name, self.name,
                ),
            }
        }
        for _ in 0..10 {
            if !self.temp.exists() || std::fs::remove_dir_all(&self.temp).is_ok() {
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
        eprintln!("warning: could not delete {}", self.temp.display());
    }
}

fn find_vhdx(dir: &Path) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_vhdx(&path) {
                return Some(found);
            }
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("vhdx"))
        {
            return Some(path);
        }
    }
    None
}

pub struct Prepared {
    pub first_start_seconds: f64,
    pub engine: String,
    pub notes: Vec<String>,
}

/// Installs the engine from the tarball, pulls the images and stops the engine again.
pub fn prepare(
    session: &mut WispSession,
    sampler: &Sampler,
    workloads: &Workloads,
) -> anyhow::Result<Prepared> {
    sampler.set_selection(Selection {
        pids: session.wispd_pid().into_iter().collect(),
        names: Vec::new(),
    });
    let first = session.start_engine(sampler)?;
    println!("==> first start, install included: {first:.1?}");
    sampler.set_vhdx(session.vhdx());
    let engine = session.docker.ping()?;
    workloads.pull(&session.docker)?;
    session.stop_engine()?;
    Ok(Prepared {
        first_start_seconds: first.as_secs_f64(),
        engine,
        notes: vec![format!(
            "Wisp ran in the disposable distro {} with default resources, and with engine.idle_timeout = 0 outside the build-idle scenario.",
            session.distro(),
        )],
    })
}

fn delta(window: &Window, idle: Option<&Window>) -> Option<f64> {
    Some(window.vm_private_mib.median? - idle?.vm_private_mib.median?)
}

/// One run of every scenario; the engine is stopped at the start and at the end.
pub fn run_once(
    session: &mut WispSession,
    sampler: &Sampler,
    clock: &Clock,
    workloads: &Workloads,
    run: usize,
    scenarios: Scenarios,
) -> anyhow::Result<Vec<ScenarioRun>> {
    let d = clock.durations;
    let mut results = Vec::new();
    let mut push = |scenario: Scenario, window: Window, extras: Extras| {
        println!(
            "    [{run}] {}: host {:.1?} MiB, vm {:.0?} MiB, distro {:.0?} MiB, engine {:.0?} MiB",
            scenario.label(),
            window.product_private_mib.median,
            window.vm_private_mib.median,
            window.distro_mib.median,
            window.engine_mib.median,
        );
        results.push(ScenarioRun {
            scenario,
            run,
            window,
            extras,
        });
    };

    println!("==> run {run}: idle, engine stopped");
    let idle = clock.window(Duration::from_secs(5), d.idle)?;
    let stopped = session.distro_state()? != Some(DistroState::Running);
    let idle_copy = idle.clone();
    push(
        Scenario::Idle,
        idle,
        Extras {
            distro_running: Some(!stopped),
            ..Extras::default()
        },
    );

    println!("==> run {run}: engine running, 0 containers");
    let start = session.start_engine(sampler)?;
    let engine = clock.tail(d.engine, d.tail)?;
    push(
        Scenario::EngineRunning,
        engine.clone(),
        Extras {
            seconds: Some(start.as_secs_f64()),
            vm_delta_mib: delta(&engine, Some(&idle_copy)),
            ..Extras::default()
        },
    );
    if scenarios == Scenarios::EngineIdle {
        session.stop_engine()?;
        return Ok(results);
    }

    println!("==> run {run}: compose stack");
    workloads.compose_up(&session.docker)?;
    let compose = clock.window(Duration::from_secs(30), d.compose.saturating_sub(30))?;
    let containers = workloads.container_memory(&session.docker)?;
    workloads.compose_down(&session.docker)?;
    push(
        Scenario::Compose,
        compose.clone(),
        Extras {
            vm_delta_mib: delta(&compose, Some(&idle_copy)),
            containers_mib: Some(containers.iter().map(|(_, b)| *b as f64).sum::<f64>() / MIB),
            ..Extras::default()
        },
    );

    println!("==> run {run}: large build");
    let from = sampler.elapsed();
    let built = workloads.build(&session.docker, run)?;
    let build = Window::of(&sampler.between(from, sampler.elapsed()));
    push(
        Scenario::Build,
        build,
        Extras {
            seconds: Some(built.as_secs_f64()),
            ..Extras::default()
        },
    );

    println!("==> run {run}: idle after the build, idle shutdown at the default 5 min");
    session.set_idle_timeout("5m")?;
    let idle_from = Instant::now();
    let after = clock.window(Duration::ZERO, 15)?;
    let settled = clock.tail(d.build_idle.saturating_sub(15), d.tail)?;
    let shutdown = session
        .wait_for_stopped_distro(Duration::from_secs(420).saturating_sub(idle_from.elapsed()))
        .ok()
        .map(|_| idle_from.elapsed().as_secs_f64());
    session.detach_reader();
    session.set_idle_timeout("0")?;
    push(
        Scenario::BuildIdle,
        settled.clone(),
        Extras {
            idle_shutdown_seconds: shutdown,
            vm_delta_mib: delta(&settled, Some(&idle_copy)),
            vm_after_build_mib: after.vm_private_mib.median,
            distro_after_build_mib: after.distro_mib.median,
            ..Extras::default()
        },
    );

    println!("==> run {run}: warm starts");
    let mut warm = Vec::new();
    for _ in 0..clock.warm_starts {
        if session.distro_state()? == Some(DistroState::Running) {
            session.stop_engine()?;
        }
        clock.pause(Duration::from_secs(3))?;
        let took = session.docker.timed(&["ps"], ENGINE_START)?;
        warm.push(took.as_secs_f64() * 1000.0);
    }
    session.attach_reader(sampler)?;
    println!("    [{run}] warm starts (ms): {warm:.0?}");
    push(
        Scenario::WarmStart,
        Window::default(),
        Extras {
            warm_start_ms: super::stats::median(&warm),
            ..Extras::default()
        },
    );

    println!("==> run {run}: GUI on the dashboard");
    let mut gui = session.launch_gui()?;
    sampler.add_root(gui.id());
    let open = clock.window(Duration::from_secs(15), d.gui);
    let _ = gui.kill();
    let _ = gui.wait();
    sampler.remove_root(gui.id());
    push(Scenario::Gui, open?, Extras::default());
    let closed = clock.window(Duration::from_secs(3), 5)?;
    push(Scenario::GuiClosed, closed, Extras::default());

    let mut private = Vec::new();
    let mut peak = Vec::new();
    for _ in 0..CLI_RUNS {
        let (p, w) = session.cli_footprint()?;
        private.push(p as f64 / MIB);
        peak.push(w as f64 / MIB);
    }
    push(
        Scenario::Cli,
        Window::default(),
        Extras {
            cli_private_mib: super::stats::median(&private),
            cli_peak_working_set_mib: super::stats::max(&peak),
            ..Extras::default()
        },
    );

    workloads.remove_build(&session.docker, run)?;
    session.stop_engine()?;
    Ok(results)
}
