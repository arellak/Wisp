//! The engine's cgroup subtree (ADR-012). Paths are relative to the cgroup2 mount of the
//! agent's own cgroup namespace: the distro's cgroup on WSL, the VM root under HCS.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use wisp_agent_proto::{CpuStats, Limits, LimitsError, MemoryStats, ReclaimMode, ReclaimReport};

pub const CONTROLLERS: [&str; 4] = ["cpu", "memory", "pids", "io"];
pub const WISP: &str = "wisp";
pub const ENGINE: &str = "wisp/engine";
pub const CONTAINERS: &str = "wisp/containers";
pub const COMPACT_MEMORY: &str = "/proc/sys/vm/compact_memory";

const MIB: u64 = 1024 * 1024;
const ENGINE_MEMORY_LOW: u64 = 64 * MIB;
const RECLAIM_KEEP: u64 = 32 * MIB;
const RECLAIM_MIN: u64 = 32 * MIB;
const CPU_PERIOD_USEC: u64 = 100_000;
const EAGAIN: i32 = 11;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum CgroupError {
    #[error("cgroup controllers {missing:?} are not available in {root}")]
    MissingControllers { root: PathBuf, missing: Vec<String> },
    #[error("cannot {action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("processes are still running in {0} after cgroup.kill")]
    StillPopulated(PathBuf),
    #[error(transparent)]
    Limits(#[from] LimitsError),
}

fn io_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> CgroupError {
    let path = path.to_path_buf();
    move |source| CgroupError::Io {
        action,
        path,
        source,
    }
}

#[derive(Debug)]
pub struct Cgroups {
    root: PathBuf,
    origin: Option<String>,
    enabled_at_root: Vec<&'static str>,
    runtime_controllers: Vec<&'static str>,
    compact_memory: PathBuf,
}

impl Cgroups {
    /// Creates `/wisp/{engine,containers}`, enables the controllers it needs and moves `pid`
    /// into `/wisp/engine`. Kills whatever a previous agent left running in `/wisp`.
    /// `origin` is the agent's cgroup from `/proc/self/cgroup`, restored on teardown.
    pub fn setup(root: &Path, pid: u32, origin: Option<String>) -> Result<Self, CgroupError> {
        Self::setup_inner(root, pid, origin, false)
    }

    /// Only after validating the fast distro's delegated cgroup namespace.
    pub fn setup_fast(root: &Path, pid: u32, origin: Option<String>) -> Result<Self, CgroupError> {
        Self::setup_inner(root, pid, origin, true)
    }

    fn setup_inner(
        root: &Path,
        pid: u32,
        origin: Option<String>,
        fast: bool,
    ) -> Result<Self, CgroupError> {
        let available = read_to_string(&root.join("cgroup.controllers"))?;
        let available = parse_controllers(&available);
        let missing: Vec<String> = CONTROLLERS
            .iter()
            .filter(|c| !available.contains(c))
            .map(|c| (*c).to_owned())
            .collect();
        if !missing.is_empty() {
            return Err(CgroupError::MissingControllers {
                root: root.to_path_buf(),
                missing,
            });
        }

        let enabled = read_to_string(&root.join("cgroup.subtree_control"))?;
        let enabled = parse_controllers(&enabled);
        let enabled_at_root: Vec<&'static str> = CONTROLLERS
            .into_iter()
            .filter(|c| !enabled.contains(c))
            .collect();
        // crun 1.31 may enable these additional controllers along the path
        // to an OCI leaf. Remember only those this distro did not already use.
        let runtime_controllers = ["cpuset", "hugetlb", "misc"]
            .into_iter()
            .filter(|c| fast && available.contains(c) && !enabled.contains(c))
            .collect();
        let cgroups = Self {
            root: root.to_path_buf(),
            origin,
            enabled_at_root,
            runtime_controllers,
            compact_memory: PathBuf::from(COMPACT_MEMORY),
        };
        if !cgroups.enabled_at_root.is_empty() {
            write(
                &root.join("cgroup.subtree_control"),
                &controller_list('+', &cgroups.enabled_at_root),
            )?;
        }

        if root.join(WISP).is_dir() {
            cgroups.kill_subtree()?;
        }
        for dir in [WISP, ENGINE, CONTAINERS] {
            let path = root.join(dir);
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io_error("create", &path)(e)),
            }
        }
        let all = controller_list('+', &CONTROLLERS);
        write(&root.join(WISP).join("cgroup.subtree_control"), &all)?;
        write(&root.join(CONTAINERS).join("cgroup.subtree_control"), &all)?;
        write(&root.join(ENGINE).join("cgroup.procs"), &pid.to_string())?;
        write(
            &root.join(ENGINE).join("memory.low"),
            &ENGINE_MEMORY_LOW.to_string(),
        )?;
        Ok(cgroups)
    }

    #[cfg(test)]
    fn with_compact_memory(mut self, path: PathBuf) -> Self {
        self.compact_memory = path;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn enabled_at_root(&self) -> &[&'static str] {
        &self.enabled_at_root
    }

    pub fn apply_limits(&self, limits: &Limits) -> Result<(), CgroupError> {
        for (file, value) in limit_writes(limits)? {
            write(&self.root.join(file), &value)?;
        }
        Ok(())
    }

    pub fn memory_stats(&self) -> Result<MemoryStats, CgroupError> {
        let wisp = self.root.join(WISP);
        let stat = read_to_string(&wisp.join("memory.stat"))?;
        let stat = parse_flat_keyed(&stat);
        let events = read_to_string(&wisp.join("memory.events"))?;
        let events = parse_flat_keyed(&events);
        let local = read_to_string(&wisp.join("memory.events.local")).ok();
        let max = read_to_string(&wisp.join("memory.max"))?;
        Ok(MemoryStats {
            current: read_u64(&wisp.join("memory.current"))?,
            max: max.trim().parse().ok(),
            anon: stat.get("anon").copied().unwrap_or(0),
            file: stat.get("file").copied().unwrap_or(0),
            file_mapped: stat.get("file_mapped").copied().unwrap_or(0),
            oom: events.get("oom").copied().unwrap_or(0),
            oom_kill: events.get("oom_kill").copied().unwrap_or(0),
            local_oom: local.map(|local| parse_flat_keyed(&local).get("oom").copied().unwrap_or(0)),
        })
    }

    pub fn cpu_stats(&self) -> Result<CpuStats, CgroupError> {
        let stat = read_to_string(&self.root.join(WISP).join("cpu.stat"))?;
        let stat = parse_flat_keyed(&stat);
        Ok(CpuStats {
            usage_usec: stat.get("usage_usec").copied().unwrap_or(0),
            nr_throttled: stat.get("nr_throttled").copied().unwrap_or(0),
            throttled_usec: stat.get("throttled_usec").copied().unwrap_or(0),
        })
    }

    /// ADR-012 `light`/`full`. The policy (when, how often) lives in wispd (GH-39).
    pub fn reclaim(&self, mode: ReclaimMode) -> Result<ReclaimReport, CgroupError> {
        let before = self.memory_stats()?;
        let requested = light_reclaim_request(before.file, before.file_mapped);
        if requested > 0 {
            let path = self.root.join(WISP).join("memory.reclaim");
            match fs::write(&path, format!("{requested} swappiness=0")) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(EAGAIN) => {}
                Err(e) => return Err(io_error("write", &path)(e)),
            }
        }
        let compacted = mode == ReclaimMode::Full;
        if compacted {
            write(&self.compact_memory, "1")?;
        }
        Ok(ReclaimReport {
            mode,
            requested_bytes: requested,
            memory_before: before.current,
            memory_after: read_u64(&self.root.join(WISP).join("memory.current"))?,
            compacted,
        })
    }

    /// Kills every process left in `/wisp` and waits until the subtree is empty.
    pub fn kill_subtree(&self) -> Result<(), CgroupError> {
        let wisp = self.root.join(WISP);
        if !populated(&wisp) {
            return Ok(());
        }
        write(&wisp.join("cgroup.kill"), "1")?;
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while populated(&wisp) {
            if Instant::now() > deadline {
                return Err(CgroupError::StillPopulated(wisp));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// Moves `pid` back to its original cgroup, kills leftovers, removes `/wisp` and disables
    /// the controllers that `setup` enabled. Best effort: returns every failure.
    pub fn teardown(self, pid: u32) -> Vec<CgroupError> {
        let mut errors = Vec::new();
        let origin = self.origin.as_deref().unwrap_or("/");
        let origin = self.root.join(origin.trim_start_matches('/'));
        if let Err(e) = write(&origin.join("cgroup.procs"), &pid.to_string()) {
            errors.push(e);
            return errors;
        }
        if let Err(e) = self.kill_subtree() {
            errors.push(e);
        }
        if let Err(e) = remove_tree(&self.root.join(WISP)) {
            errors.push(e);
        }
        let mut restore = self.enabled_at_root;
        if !self.runtime_controllers.is_empty() {
            match read_to_string(&self.root.join("cgroup.subtree_control")) {
                Ok(text) => {
                    let current = parse_controllers(&text);
                    restore.extend(
                        self.runtime_controllers
                            .into_iter()
                            .filter(|c| current.contains(c)),
                    );
                }
                Err(e) => errors.push(e),
            }
        }
        if !restore.is_empty()
            && let Err(e) = write(
                &self.root.join("cgroup.subtree_control"),
                &controller_list('-', &restore),
            )
        {
            errors.push(e);
        }
        errors
    }
}

fn remove_tree(dir: &Path) -> Result<(), CgroupError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error("list", dir)(e)),
    };
    for entry in entries {
        let entry = entry.map_err(io_error("list", dir))?;
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_tree(&entry.path())?;
        }
    }
    fs::remove_dir(dir).map_err(io_error("remove", dir))
}

fn populated(cgroup: &Path) -> bool {
    fs::read_to_string(cgroup.join("cgroup.events"))
        .map(|events| parse_flat_keyed(&events).get("populated") == Some(&1))
        .unwrap_or(false)
}

pub(crate) fn read_to_string(path: &Path) -> Result<String, CgroupError> {
    fs::read_to_string(path).map_err(io_error("read", path))
}

pub(crate) fn read_u64(path: &Path) -> Result<u64, CgroupError> {
    let text = read_to_string(path)?;
    text.trim().parse().map_err(|_| CgroupError::Io {
        action: "parse",
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidData, text.trim().to_owned()),
    })
}

fn write(path: &Path, value: &str) -> Result<(), CgroupError> {
    fs::write(path, value).map_err(io_error("write", path))
}

fn controller_list(sign: char, controllers: &[&str]) -> String {
    controllers
        .iter()
        .map(|c| format!("{sign}{c}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn parse_controllers(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

/// Parses `memory.stat`, `memory.events`, `cpu.stat` and `cgroup.events`.
pub fn parse_flat_keyed(text: &str) -> BTreeMap<&str, u64> {
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(' ')?;
            Some((key, value.trim().parse().ok()?))
        })
        .collect()
}

/// The cgroup v2 path in `/proc/self/cgroup` (`0::/non-systemd`).
pub fn own_cgroup(proc_self_cgroup: &str) -> Option<String> {
    proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::to_owned)
}

/// Unmapped page cache minus 32 MiB, or 0 when that is not worth more than 32 MiB.
pub fn light_reclaim_request(file: u64, file_mapped: u64) -> u64 {
    let request = file
        .saturating_sub(file_mapped)
        .saturating_sub(RECLAIM_KEEP);
    if request > RECLAIM_MIN { request } else { 0 }
}

pub fn limit_writes(limits: &Limits) -> Result<Vec<(&'static str, String)>, LimitsError> {
    limits.validate()?;
    let bytes = |value: Option<u64>| value.map_or_else(|| "max".to_owned(), |v| v.to_string());
    let cpu = match limits.cpus {
        Some(cpus) => format!("{} {CPU_PERIOD_USEC}", cpu_quota(cpus)),
        None => format!("max {CPU_PERIOD_USEC}"),
    };
    Ok(vec![
        ("wisp/memory.max", bytes(limits.memory_max)),
        ("wisp/memory.swap.max", bytes(limits.swap_max)),
        ("wisp/cpu.max", cpu),
        ("wisp/containers/memory.high", bytes(limits.memory_high)),
    ])
}

fn cpu_quota(cpus: f64) -> u64 {
    let quota = (cpus * CPU_PERIOD_USEC as f64).round();
    if quota < 1000.0 {
        1000
    } else if quota >= u64::MAX as f64 {
        u64::MAX
    } else {
        quota as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("cgroup.controllers"),
            "cpuset cpu io memory hugetlb pids rdma\n",
        )
        .unwrap();
        fs::write(dir.path().join("cgroup.subtree_control"), "memory\n").unwrap();
        fs::create_dir(dir.path().join("non-systemd")).unwrap();
        dir
    }

    #[test]
    fn dockerd_cgroup_parent_is_the_containers_group() {
        assert_eq!(
            wisp_agent_proto::daemon::CGROUP_PARENT,
            format!("/{CONTAINERS}"),
        );
    }

    #[test]
    fn setup_creates_the_layout_and_enables_only_missing_controllers() {
        let root = fake_root();
        let cgroups = Cgroups::setup(root.path(), 42, Some("/non-systemd".to_owned())).unwrap();
        assert_eq!(cgroups.enabled_at_root(), ["cpu", "pids", "io"]);
        assert_eq!(
            fs::read_to_string(root.path().join("cgroup.subtree_control")).unwrap(),
            "+cpu +pids +io",
        );
        assert_eq!(
            fs::read_to_string(root.path().join("wisp/cgroup.subtree_control")).unwrap(),
            "+cpu +memory +pids +io",
        );
        assert_eq!(
            fs::read_to_string(root.path().join("wisp/engine/cgroup.procs")).unwrap(),
            "42",
        );
        assert!(root.path().join("wisp/containers").is_dir());
    }

    #[test]
    fn only_a_newly_activated_crun_controller_is_restored_in_the_fast_distro() {
        let root = fake_root();
        let control = root.path().join("cgroup.subtree_control");
        fs::write(&control, "cpu memory io pids cpuset\n").unwrap();
        let groups = Cgroups::setup_fast(root.path(), 42, None).unwrap();
        assert_eq!(groups.runtime_controllers, ["hugetlb"]);
        fs::write(&control, "cpu memory io pids cpuset hugetlb rdma\n").unwrap();
        // The fake root is an ordinary directory and does not have cgroupfs
        // removal semantics. Only inspect the restoration write.
        let _errors = groups.teardown(42);
        assert_eq!(fs::read_to_string(control).unwrap(), "-hugetlb");
    }

    #[test]
    fn setup_refuses_without_controllers() {
        let root = fake_root();
        fs::write(root.path().join("cgroup.controllers"), "cpu pids\n").unwrap();
        let err = Cgroups::setup(root.path(), 1, None).unwrap_err();
        assert!(
            matches!(&err, CgroupError::MissingControllers { missing, .. } if missing == &["memory", "io"]),
            "{err}",
        );
    }

    #[test]
    fn limits_map_to_cgroup_files() {
        let writes = limit_writes(&Limits {
            memory_max: Some(2 << 30),
            swap_max: Some(0),
            memory_high: None,
            cpus: Some(1.5),
        })
        .unwrap();
        assert_eq!(
            writes,
            [
                ("wisp/memory.max", "2147483648".to_owned()),
                ("wisp/memory.swap.max", "0".to_owned()),
                ("wisp/cpu.max", "150000 100000".to_owned()),
                ("wisp/containers/memory.high", "max".to_owned()),
            ],
        );
        let unlimited = limit_writes(&Limits::default()).unwrap();
        assert_eq!(unlimited[2].1, "max 100000");
        assert!(
            limit_writes(&Limits {
                memory_high: Some(1 << 30),
                swap_max: Some(0),
                ..Limits::default()
            })
            .is_err(),
        );
    }

    #[test]
    fn live_limits_and_light_reclaim_leave_the_parent_and_its_siblings_untouched() {
        let root = fake_root();
        let cgroups = Cgroups::setup(root.path(), 42, None)
            .unwrap()
            .with_compact_memory(root.path().join("compact_memory"));
        let wisp = root.path().join(WISP);
        let sibling = root.path().join("non-systemd");
        let protected = [root.path(), &sibling].map(|dir| {
            [
                "memory.max",
                "memory.swap.max",
                "cpu.max",
                "memory.high",
                "memory.reclaim",
                "cgroup.subtree_control",
                "compact_memory",
                "drop_caches",
            ]
            .map(|file| dir.join(file))
        });
        for path in protected.iter().flatten() {
            fs::write(path, "unchanged").unwrap();
        }
        fs::write(wisp.join("memory.current"), "1073741824").unwrap();
        fs::write(wisp.join("memory.stat"), "file 536870912\nfile_mapped 0\n").unwrap();
        fs::write(wisp.join("memory.events"), "oom 0\n").unwrap();

        cgroups
            .apply_limits(&Limits {
                memory_max: Some(2 << 30),
                swap_max: Some(1 << 30),
                memory_high: Some(1 << 30),
                cpus: Some(1.5),
            })
            .unwrap();
        let report = cgroups.reclaim(ReclaimMode::Light).unwrap();
        assert!(!report.compacted);
        for (file, value) in [
            ("memory.max", "2147483648"),
            ("memory.swap.max", "1073741824"),
            ("containers/memory.high", "1073741824"),
            ("cpu.max", "150000 100000"),
            ("memory.reclaim", "503316480 swappiness=0"),
        ] {
            assert_eq!(
                fs::read_to_string(wisp.join(file)).unwrap(),
                value,
                "{file}",
            );
        }
        for path in protected.iter().flatten() {
            assert_eq!(fs::read_to_string(path).unwrap(), "unchanged", "{path:?}");
        }
    }

    #[test]
    fn stats_and_reclaim_read_the_wisp_cgroup() {
        let root = fake_root();
        let cgroups = Cgroups::setup(root.path(), 1, None)
            .unwrap()
            .with_compact_memory(root.path().join("compact_memory"));
        let wisp = root.path().join("wisp");
        fs::write(wisp.join("memory.current"), "1073741824\n").unwrap();
        fs::write(wisp.join("memory.max"), "max\n").unwrap();
        fs::write(
            wisp.join("memory.stat"),
            "anon 100\nfile 943718400\nfile_mapped 104857600\n",
        )
        .unwrap();
        fs::write(
            wisp.join("memory.events"),
            "low 0\nhigh 0\nmax 3\noom 2\noom_kill 1\n",
        )
        .unwrap();
        fs::write(
            wisp.join("cpu.stat"),
            "usage_usec 5\nnr_throttled 2\nthrottled_usec 9\n",
        )
        .unwrap();

        let memory = cgroups.memory_stats().unwrap();
        assert_eq!(memory.current, 1 << 30);
        assert_eq!(memory.max, None);
        assert_eq!(memory.oom_kill, 1);
        assert_eq!(
            memory.local_oom, None,
            "kernels before 5.2 have no local events",
        );
        fs::write(
            wisp.join("memory.events.local"),
            "max 1
oom 1
oom_kill 0
",
        )
        .unwrap();
        assert_eq!(cgroups.memory_stats().unwrap().local_oom, Some(1));
        assert_eq!(cgroups.cpu_stats().unwrap().nr_throttled, 2);

        let report = cgroups.reclaim(ReclaimMode::Full).unwrap();
        assert_eq!(report.requested_bytes, 943718400 - 104857600 - 32 * MIB);
        assert_eq!(
            fs::read_to_string(wisp.join("memory.reclaim")).unwrap(),
            format!("{} swappiness=0", report.requested_bytes),
        );
        assert!(report.compacted);
        assert_eq!(
            fs::read_to_string(root.path().join("compact_memory")).unwrap(),
            "1",
        );
    }

    #[test]
    fn light_reclaim_skips_small_caches() {
        assert_eq!(light_reclaim_request(150 * MIB, 93 * MIB), 0);
        assert_eq!(light_reclaim_request(MIB, 2 * MIB), 0);
        assert_eq!(light_reclaim_request(1000 * MIB, 100 * MIB), 868 * MIB);
    }

    #[test]
    fn light_reclaim_frees_the_cache_an_engine_start_reads_in() {
        assert_eq!(light_reclaim_request(206 * MIB, 92 * MIB), 82 * MIB);
    }

    #[test]
    fn parses_proc_self_cgroup() {
        assert_eq!(
            own_cgroup("0::/non-systemd\n").as_deref(),
            Some("/non-systemd"),
        );
        assert_eq!(own_cgroup("1:name=systemd:/\n"), None);
    }
}
