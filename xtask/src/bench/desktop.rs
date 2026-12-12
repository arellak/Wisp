//! The Docker Desktop target: the user's running engine, read and used only through its
//! pipe. Docker Desktop itself is never started, stopped or reconfigured.

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, ensure};

use super::{
    Clock, Paths,
    docker::{Docker, SHORT},
    report::{Extras, Scenario, ScenarioRun},
    sampler::{Sampler, Selection},
    stats::Window,
    workload::{Inventory, PROJECT, Workloads, build_tag, images_added},
};

pub const PROCESSES: [&str; 10] = [
    "Docker Desktop.exe",
    "com.docker.backend.exe",
    "com.docker.build.exe",
    "com.docker.service",
    "com.docker.proxy.exe",
    "com.docker.dev-envs.exe",
    "com.docker.extensions.exe",
    "vpnkit.exe",
    "vpnkit-bridge.exe",
    "docker-sandbox.exe",
];

const DATA_DISKS: [&str; 3] = [
    r"Docker\wsl\disk\docker_data.vhdx",
    r"Docker\wsl\data\ext4.vhdx",
    r"Docker\wsl\main\ext4.vhdx",
];

pub fn data_disk() -> Option<PathBuf> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    DATA_DISKS
        .into_iter()
        .map(|disk| local.join(disk))
        .find(|path| path.is_file())
}

pub struct DesktopSession {
    pub docker: Docker,
    before: Inventory,
    pending_builds: Vec<usize>,
    compose_started: bool,
}

pub struct Prepared {
    pub engine: String,
    pub notes: Vec<String>,
}

impl DesktopSession {
    pub fn open(paths: &Paths, pipe: &str, scratch: &std::path::Path) -> anyhow::Result<Self> {
        let docker = Docker::new(&paths.dist, pipe, scratch.join("docker-config"))?;
        docker.ping().with_context(|| {
            format!("Docker Desktop's engine does not answer on \\\\.\\pipe\\{pipe}; it must already be running (the benchmark never starts it)")
        })?;
        let before = Inventory::read(&docker)?;
        let leftovers = before.benchmark_leftovers();
        ensure!(
            leftovers.is_empty(),
            "the engine already holds benchmark objects, remove them first: {leftovers:?}",
        );
        Ok(Self {
            docker,
            before,
            pending_builds: Vec::new(),
            compose_started: false,
        })
    }

    pub fn prepare(
        &mut self,
        sampler: &Sampler,
        workloads: &Workloads,
    ) -> anyhow::Result<Prepared> {
        sampler.set_selection(Selection {
            pids: Vec::new(),
            names: PROCESSES.iter().map(|n| (*n).to_owned()).collect(),
        });
        sampler.set_vhdx(data_disk());
        let engine = self.docker.ping()?;
        workloads.pull(&self.docker)?;
        let running = self.before.running.len();
        Ok(Prepared {
            engine,
            notes: vec![
                format!(
                    "Docker Desktop was measured with {running} of the user's own containers running; they were not touched.",
                ),
                format!(
                    "Images pulled for the benchmark and removed afterwards: {:?}.",
                    images_added(&self.before),
                ),
            ],
        })
    }

    pub fn run_once(
        &mut self,
        sampler: &Sampler,
        clock: &Clock,
        workloads: &Workloads,
        run: usize,
    ) -> anyhow::Result<Vec<ScenarioRun>> {
        let d = clock.durations;
        let mut results = Vec::new();
        let mut push = |scenario: Scenario, window: Window, extras: Extras| {
            println!(
                "    [{run}] {}: host {:.1?} MiB, vm {:.0?} MiB",
                scenario.label(),
                window.product_private_mib.median,
                window.vm_private_mib.median,
            );
            results.push(ScenarioRun {
                scenario,
                run,
                window,
                extras,
            });
        };
        let delta = |window: &Window, idle: &Window| {
            Some(window.vm_private_mib.median? - idle.vm_private_mib.median?)
        };

        println!("==> run {run}: idle");
        let idle = clock.window(Duration::from_secs(5), d.idle)?;
        push(Scenario::Idle, idle.clone(), Extras::default());

        println!("==> run {run}: compose stack");
        self.compose_started = true;
        workloads.compose_up(&self.docker)?;
        let compose = clock.window(Duration::from_secs(30), d.compose.saturating_sub(30))?;
        let containers = workloads.container_memory(&self.docker)?;
        workloads.compose_down(&self.docker)?;
        self.compose_started = false;
        push(
            Scenario::Compose,
            compose.clone(),
            Extras {
                vm_delta_mib: delta(&compose, &idle),
                containers_mib: Some(
                    containers.iter().map(|(_, b)| *b as f64).sum::<f64>() / (1024.0 * 1024.0),
                ),
                ..Extras::default()
            },
        );

        println!("==> run {run}: large build");
        let from = sampler.elapsed();
        self.pending_builds.push(run);
        let built = workloads.build(&self.docker, run)?;
        push(
            Scenario::Build,
            Window::of(&sampler.between(from, sampler.elapsed())),
            Extras {
                seconds: Some(built.as_secs_f64()),
                ..Extras::default()
            },
        );

        println!("==> run {run}: idle after the build");
        let after = clock.window(Duration::ZERO, 15)?;
        let settled = clock.tail(d.build_idle.saturating_sub(15), d.tail)?;
        push(
            Scenario::BuildIdle,
            settled.clone(),
            Extras {
                vm_delta_mib: delta(&settled, &idle),
                vm_after_build_mib: after.vm_private_mib.median,
                ..Extras::default()
            },
        );
        workloads.remove_build(&self.docker, run)?;
        self.pending_builds.retain(|r| *r != run);
        Ok(results)
    }

    /// Removes exactly what the benchmark added, then proves nothing with its prefix is left.
    pub fn clean(&mut self, workloads: &Workloads) -> anyhow::Result<()> {
        if self.compose_started {
            workloads.compose_down(&self.docker)?;
        }
        for run in std::mem::take(&mut self.pending_builds) {
            let now = Inventory::read(&self.docker)?;
            if now.images.contains(&build_tag(run)) {
                workloads.remove_build(&self.docker, run)?;
            }
        }
        for image in images_added(&self.before) {
            let now = Inventory::read(&self.docker)?;
            if now.images.contains(image) {
                self.docker.run(&["image", "rm", image], SHORT)?;
            }
        }
        let after = Inventory::read(&self.docker)?;
        let leftovers = after.benchmark_leftovers();
        ensure!(leftovers.is_empty(), "left behind: {leftovers:?}");
        ensure!(
            self.before.running.is_subset(&after.running),
            "a container that ran before the benchmark is no longer running",
        );
        ensure!(
            !after.containers.iter().any(|c| c.starts_with(PROJECT)),
            "compose containers are still there",
        );
        Ok(())
    }
}
