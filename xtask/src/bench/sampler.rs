use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Stdio},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::Context;
use wisp_platform::{
    disk::file_allocation,
    vm_memory::{ProcessEntry, ProcessHandle, list_processes},
};

use super::parse;
use crate::wsl::{self, User};

const PERIOD: Duration = Duration::from_secs(1);
const STALE: Duration = Duration::from_secs(3);
const VMMEM: &str = "vmmemwsl";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    /// Seconds since the sampler started.
    pub at: f64,
    pub product_private: u64,
    pub by_process: BTreeMap<String, u64>,
    /// Percent of all logical processors since the previous sample.
    pub product_cpu: Option<f64>,
    pub vm_private: Option<u64>,
    pub vm_working_set: Option<u64>,
    pub vm_cpu: Option<f64>,
    pub distro_memory: Option<u64>,
    pub engine_memory: Option<u64>,
    pub engine_cpu: Option<f64>,
    pub vhdx_allocated: Option<u64>,
}

/// Which host processes belong to the product: these roots and all their descendants.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    pub pids: Vec<u32>,
    pub names: Vec<String>,
}

impl Selection {
    fn is_root(&self, entry: &ProcessEntry) -> bool {
        self.pids.contains(&entry.pid)
            || self
                .names
                .iter()
                .any(|name| is_exe(&entry.exe, name.trim_end_matches(".exe")))
    }
}

/// The roots and every process whose parent chain reaches a root.
pub fn select_tree(
    entries: &[ProcessEntry],
    is_root: impl Fn(&ProcessEntry) -> bool,
) -> Vec<&ProcessEntry> {
    let mut selected: HashSet<u32> = entries
        .iter()
        .filter(|e| is_root(e))
        .map(|e| e.pid)
        .collect();
    loop {
        let before = selected.len();
        for entry in entries {
            if entry.parent_pid != 0
                && entry.parent_pid != entry.pid
                && selected.contains(&entry.parent_pid)
            {
                selected.insert(entry.pid);
            }
        }
        if selected.len() == before {
            break;
        }
    }
    entries
        .iter()
        .filter(|e| selected.contains(&e.pid))
        .collect()
}

/// `name` with or without `.exe`, in any case: the memory-manager process has no extension.
pub fn is_exe(exe: &str, name: &str) -> bool {
    let stem = exe
        .len()
        .checked_sub(4)
        .filter(|at| exe.is_char_boundary(*at) && exe[*at..].eq_ignore_ascii_case(".exe"))
        .map_or(exe, |at| &exe[..at]);
    stem.eq_ignore_ascii_case(name)
}

pub fn cpu_percent(cpu: Duration, wall: Duration, processors: usize) -> Option<f64> {
    let wall = wall.as_secs_f64();
    (wall > 0.0 && processors > 0).then(|| cpu.as_secs_f64() / wall / processors as f64 * 100.0)
}

#[derive(Debug, Clone, Copy)]
struct CgroupReading {
    at: Instant,
    distro_memory: u64,
    engine_memory: Option<u64>,
    engine_cpu: Option<f64>,
}

#[derive(Default)]
struct Shared {
    selection: Selection,
    vhdx: Option<PathBuf>,
    cgroup: Option<CgroupReading>,
    samples: Vec<Sample>,
    unreadable: BTreeSet<String>,
}

pub struct Sampler {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    started: Instant,
}

fn processors() -> usize {
    thread::available_parallelism().map_or(1, usize::from)
}

struct Tracked {
    handle: ProcessHandle,
    exe: String,
    cpu: Option<Duration>,
}

struct Loop {
    shared: Arc<Mutex<Shared>>,
    started: Instant,
    processors: usize,
    tracked: HashMap<u32, Tracked>,
    vm: Option<(u32, Tracked)>,
    previous: Instant,
}

impl Loop {
    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let wall = now - self.previous;
        self.previous = now;
        let (selection, vhdx, cgroup) = {
            let shared = self.lock();
            (shared.selection.clone(), shared.vhdx.clone(), shared.cgroup)
        };
        let entries = list_processes().unwrap_or_default();
        let mut sample = Sample {
            at: (now - self.started).as_secs_f64(),
            ..Sample::default()
        };
        let mut cpu = Duration::ZERO;
        let mut any_previous = false;
        let mut alive = HashMap::new();
        let mut unreadable = Vec::new();
        for entry in select_tree(&entries, |e| selection.is_root(e)) {
            let tracked = match self.tracked.remove(&entry.pid) {
                Some(tracked) if tracked.exe == entry.exe => Some(tracked),
                _ => ProcessHandle::open(entry.pid).ok().map(|handle| Tracked {
                    handle,
                    exe: entry.exe.clone(),
                    cpu: None,
                }),
            };
            let Some(mut tracked) = tracked else {
                unreadable.push(entry.exe.clone());
                continue;
            };
            let Ok(memory) = tracked.handle.memory() else {
                continue;
            };
            sample.product_private += memory.private_working_set;
            *sample.by_process.entry(entry.exe.clone()).or_default() += memory.private_working_set;
            if let Some(before) = tracked.cpu {
                cpu += memory.cpu_time.saturating_sub(before);
                any_previous = true;
            }
            tracked.cpu = Some(memory.cpu_time);
            alive.insert(entry.pid, tracked);
        }
        self.tracked = alive;
        if any_previous {
            sample.product_cpu = cpu_percent(cpu, wall, self.processors);
        } else if sample.by_process.is_empty() {
            sample.product_cpu = Some(0.0);
        }
        self.sample_vm(&entries, wall, &mut sample);
        if let Some(reading) = cgroup.filter(|r| now.duration_since(r.at) < STALE) {
            sample.distro_memory = Some(reading.distro_memory);
            sample.engine_memory = reading.engine_memory;
            sample.engine_cpu = reading.engine_cpu;
        }
        sample.vhdx_allocated = vhdx
            .and_then(|path| file_allocation(&path).ok())
            .map(|a| a.allocated_bytes);
        let mut shared = self.lock();
        shared.unreadable.extend(unreadable);
        shared.samples.push(sample);
    }

    fn sample_vm(&mut self, entries: &[ProcessEntry], wall: Duration, sample: &mut Sample) {
        let Some(vm) = entries.iter().find(|e| e.exe.eq_ignore_ascii_case(VMMEM)) else {
            self.vm = None;
            return;
        };
        if self.vm.as_ref().is_none_or(|(pid, _)| *pid != vm.pid) {
            self.vm = ProcessHandle::open(vm.pid).ok().map(|handle| {
                (
                    vm.pid,
                    Tracked {
                        handle,
                        exe: vm.exe.clone(),
                        cpu: None,
                    },
                )
            });
        }
        let Some((_, tracked)) = self.vm.as_mut() else {
            return;
        };
        let Ok(memory) = tracked.handle.memory() else {
            return;
        };
        sample.vm_private = Some(memory.private_working_set);
        sample.vm_working_set = Some(memory.working_set);
        if let Some(before) = tracked.cpu {
            sample.vm_cpu = cpu_percent(
                memory.cpu_time.saturating_sub(before),
                wall,
                self.processors,
            );
        }
        tracked.cpu = Some(memory.cpu_time);
    }
}

impl Sampler {
    pub fn start() -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let mut state = Loop {
            shared: Arc::clone(&shared),
            started,
            processors: processors(),
            tracked: HashMap::new(),
            vm: None,
            previous: started,
        };
        let stopping = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut next = started;
            while !stopping.load(Ordering::SeqCst) {
                state.tick();
                next += PERIOD;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else {
                    next = now;
                }
            }
        });
        Self {
            shared,
            stop,
            thread: Some(thread),
            started,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_selection(&self, selection: Selection) {
        self.lock().selection = selection;
    }

    pub fn add_root(&self, pid: u32) {
        self.lock().selection.pids.push(pid);
    }

    pub fn remove_root(&self, pid: u32) {
        self.lock().selection.pids.retain(|p| *p != pid);
    }

    pub fn set_vhdx(&self, path: Option<PathBuf>) {
        self.lock().vhdx = path;
    }

    pub fn elapsed(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn between(&self, from: f64, to: f64) -> Vec<Sample> {
        self.lock()
            .samples
            .iter()
            .filter(|s| s.at >= from && s.at <= to)
            .cloned()
            .collect()
    }

    pub fn unreadable(&self) -> Vec<String> {
        self.lock().unreadable.iter().cloned().collect()
    }

    fn cgroup_sink(&self) -> Arc<Mutex<Shared>> {
        Arc::clone(&self.shared)
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const CGROUP_SCRIPT: &str = "while :; do \
    d=$(cat /sys/fs/cgroup/memory.current); \
    if [ -r /sys/fs/cgroup/wisp/memory.current ]; then \
    e=$(cat /sys/fs/cgroup/wisp/memory.current); \
    u=$(sed -n 's/^usage_usec //p' /sys/fs/cgroup/wisp/cpu.stat); \
    else e=-; u=-; fi; \
    echo \"$d $e $u\"; sleep 1; done";

/// Reads the distro's and the engine's cgroup once a second through one long-lived `wsl.exe`.
/// It keeps no distro alive that is not running already: start it only while the engine runs.
pub struct CgroupReader {
    child: Child,
    thread: Option<JoinHandle<()>>,
}

impl CgroupReader {
    pub fn start(sampler: &Sampler, distro: &str) -> anyhow::Result<Self> {
        let mut child = wsl::exec(distro, User::Root, "/bin/sh", &["-c", CGROUP_SCRIPT])?
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start the cgroup reader")?;
        let stdout = child.stdout.take().context("stdout is not piped")?;
        let shared = sampler.cgroup_sink();
        let processors = processors();
        let thread = thread::spawn(move || {
            let mut previous: Option<(Instant, u64)> = None;
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Some(parsed) = parse::cgroup_line(&line) else {
                    continue;
                };
                let now = Instant::now();
                let engine_cpu = match (previous, parsed.engine_usage_usec) {
                    (Some((at, before)), Some(usage)) => cpu_percent(
                        Duration::from_micros(usage.saturating_sub(before)),
                        now - at,
                        processors,
                    ),
                    _ => None,
                };
                previous = parsed.engine_usage_usec.map(|usage| (now, usage));
                shared.lock().unwrap_or_else(PoisonError::into_inner).cgroup =
                    Some(CgroupReading {
                        at: now,
                        distro_memory: parsed.distro_memory,
                        engine_memory: parsed.engine_memory,
                        engine_cpu,
                    });
            }
        });
        Ok(Self {
            child,
            thread: Some(thread),
        })
    }
}

impl Drop for CgroupReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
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
    fn selects_roots_and_all_descendants() {
        let entries = [
            entry(0, 0, "[System Process]"),
            entry(10, 1, "wispd.exe"),
            entry(11, 10, "wsl.exe"),
            entry(12, 11, "conhost.exe"),
            entry(20, 1, "Docker Desktop.exe"),
            entry(21, 20, "Docker Desktop.exe"),
            entry(30, 1, "explorer.exe"),
        ];
        let wisp: Vec<u32> = select_tree(&entries, |e| e.pid == 10)
            .iter()
            .map(|e| e.pid)
            .collect();
        assert_eq!(wisp, vec![10, 11, 12]);
        let selection = Selection {
            pids: Vec::new(),
            names: vec!["docker desktop.exe".to_owned()],
        };
        let desktop: Vec<u32> = select_tree(&entries, |e| selection.is_root(e))
            .iter()
            .map(|e| e.pid)
            .collect();
        assert_eq!(desktop, vec![20, 21]);
    }

    #[test]
    fn children_of_the_idle_process_are_not_descendants() {
        let entries = [entry(0, 0, "[System Process]"), entry(4, 0, "System")];
        assert!(select_tree(&entries, |e| e.pid == 0).len() == 1);
    }

    #[test]
    fn the_vm_process_matches_with_and_without_extension() {
        assert!(is_exe("vmmemWSL", VMMEM));
        assert!(is_exe("VMMEMWSL.EXE", VMMEM));
        assert!(!is_exe("vmmem", VMMEM));
        assert!(!is_exe("vmmemWSL2", VMMEM));
        assert!(!is_exe("é", VMMEM));
    }

    #[test]
    fn cpu_is_a_share_of_all_processors() {
        let percent = cpu_percent(Duration::from_millis(500), Duration::from_secs(1), 4);
        assert_eq!(percent, Some(12.5));
        assert_eq!(cpu_percent(Duration::ZERO, Duration::ZERO, 4), None);
    }
}
