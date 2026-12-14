//! cgroup v2 task accounting. The Stats RPC carries the cgroups v3
//! io.containerd.cgroups.v2.Metrics wire format, including CPU microseconds.

use std::{fs, io, path::Path};

use prost::Message;

use super::wire::{self, Stats};
use crate::cgroup::parse_flat_keyed;

#[derive(Clone, PartialEq, Message)]
struct Metrics {
    #[prost(message, optional, tag = "1")]
    pids: Option<Pids>,
    #[prost(message, optional, tag = "2")]
    cpu: Option<Cpu>,
    #[prost(message, optional, tag = "4")]
    memory: Option<Memory>,
    #[prost(message, optional, tag = "6")]
    io: Option<Io>,
    #[prost(message, optional, tag = "8")]
    memory_events: Option<MemoryEvents>,
}

#[derive(Clone, PartialEq, Message)]
struct Pids {
    #[prost(uint64, tag = "1")]
    current: u64,
    #[prost(uint64, tag = "2")]
    limit: u64,
}

#[derive(Clone, PartialEq, Message)]
struct Cpu {
    #[prost(uint64, tag = "1")]
    usage_usec: u64,
    #[prost(uint64, tag = "2")]
    user_usec: u64,
    #[prost(uint64, tag = "3")]
    system_usec: u64,
    #[prost(uint64, tag = "4")]
    nr_periods: u64,
    #[prost(uint64, tag = "5")]
    nr_throttled: u64,
    #[prost(uint64, tag = "6")]
    throttled_usec: u64,
    #[prost(uint64, tag = "8")]
    nr_bursts: u64,
    #[prost(uint64, tag = "9")]
    burst_usec: u64,
}

#[derive(Clone, PartialEq, Message)]
struct Memory {
    #[prost(uint64, tag = "1")]
    anon: u64,
    #[prost(uint64, tag = "2")]
    file: u64,
    #[prost(uint64, tag = "3")]
    kernel_stack: u64,
    #[prost(uint64, tag = "4")]
    slab: u64,
    #[prost(uint64, tag = "5")]
    sock: u64,
    #[prost(uint64, tag = "6")]
    shmem: u64,
    #[prost(uint64, tag = "7")]
    file_mapped: u64,
    #[prost(uint64, tag = "8")]
    file_dirty: u64,
    #[prost(uint64, tag = "9")]
    file_writeback: u64,
    #[prost(uint64, tag = "10")]
    anon_thp: u64,
    #[prost(uint64, tag = "11")]
    inactive_anon: u64,
    #[prost(uint64, tag = "12")]
    active_anon: u64,
    #[prost(uint64, tag = "13")]
    inactive_file: u64,
    #[prost(uint64, tag = "14")]
    active_file: u64,
    #[prost(uint64, tag = "15")]
    unevictable: u64,
    #[prost(uint64, tag = "16")]
    slab_reclaimable: u64,
    #[prost(uint64, tag = "17")]
    slab_unreclaimable: u64,
    #[prost(uint64, tag = "18")]
    pgfault: u64,
    #[prost(uint64, tag = "19")]
    pgmajfault: u64,
    #[prost(uint64, tag = "20")]
    workingset_refault: u64,
    #[prost(uint64, tag = "21")]
    workingset_activate: u64,
    #[prost(uint64, tag = "22")]
    workingset_nodereclaim: u64,
    #[prost(uint64, tag = "23")]
    pgrefill: u64,
    #[prost(uint64, tag = "24")]
    pgscan: u64,
    #[prost(uint64, tag = "25")]
    pgsteal: u64,
    #[prost(uint64, tag = "26")]
    pgactivate: u64,
    #[prost(uint64, tag = "27")]
    pgdeactivate: u64,
    #[prost(uint64, tag = "28")]
    pglazyfree: u64,
    #[prost(uint64, tag = "29")]
    pglazyfreed: u64,
    #[prost(uint64, tag = "30")]
    thp_fault_alloc: u64,
    #[prost(uint64, tag = "31")]
    thp_collapse_alloc: u64,
    #[prost(uint64, tag = "32")]
    usage: u64,
    #[prost(uint64, tag = "33")]
    usage_limit: u64,
    #[prost(uint64, tag = "34")]
    swap_usage: u64,
    #[prost(uint64, tag = "35")]
    swap_limit: u64,
    #[prost(uint64, tag = "36")]
    max_usage: u64,
    #[prost(uint64, tag = "37")]
    swap_max_usage: u64,
}

#[derive(Clone, PartialEq, Message)]
struct MemoryEvents {
    #[prost(uint64, tag = "1")]
    low: u64,
    #[prost(uint64, tag = "2")]
    high: u64,
    #[prost(uint64, tag = "3")]
    max: u64,
    #[prost(uint64, tag = "4")]
    oom: u64,
    #[prost(uint64, tag = "5")]
    oom_kill: u64,
    #[prost(uint64, tag = "6")]
    oom_group_kill: u64,
}

#[derive(Clone, PartialEq, Message)]
struct Io {
    #[prost(message, repeated, tag = "1")]
    usage: Vec<Device>,
}

#[derive(Clone, PartialEq, Message)]
struct Device {
    #[prost(uint64, tag = "1")]
    major: u64,
    #[prost(uint64, tag = "2")]
    minor: u64,
    #[prost(uint64, tag = "3")]
    rbytes: u64,
    #[prost(uint64, tag = "4")]
    wbytes: u64,
    #[prost(uint64, tag = "5")]
    rios: u64,
    #[prost(uint64, tag = "6")]
    wios: u64,
}

fn number(dir: &Path, file: &str) -> io::Result<u64> {
    let value = fs::read_to_string(dir.join(file))?;
    match value.trim() {
        "max" => Ok(u64::MAX),
        value => value
            .parse()
            .map_err(|_| io::Error::other(format!("invalid {file}"))),
    }
}

fn device(line: &str) -> Option<Device> {
    let mut fields = line.split_ascii_whitespace();
    let (major, minor) = fields.next()?.split_once(':')?;
    let mut device = Device {
        major: major.parse().ok()?,
        minor: minor.parse().ok()?,
        ..Default::default()
    };
    for field in fields {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        let Ok(value) = value.parse() else { continue };
        match key {
            "rbytes" => device.rbytes = value,
            "wbytes" => device.wbytes = value,
            "rios" => device.rios = value,
            "wios" => device.wios = value,
            _ => {}
        }
    }
    Some(device)
}

fn memory_events(dir: &Path) -> io::Result<MemoryEvents> {
    let text = fs::read_to_string(dir.join("memory.events"))?;
    let fields = parse_flat_keyed(&text);
    let value = |key: &str| fields.get(key).copied().unwrap_or_default();
    Ok(MemoryEvents {
        low: value("low"),
        high: value("high"),
        max: value("max"),
        oom: value("oom"),
        oom_kill: value("oom_kill"),
        oom_group_kill: value("oom_group_kill"),
    })
}

pub fn oom_kills(dir: &Path) -> io::Result<u64> {
    Ok(memory_events(dir)?.oom_kill)
}

pub fn read(dir: &Path) -> io::Result<Stats> {
    let text = fs::read_to_string(dir.join("cpu.stat"))?;
    let cpu = parse_flat_keyed(&text);
    let value = |key: &str| cpu.get(key).copied().unwrap_or_default();
    let cpu = Cpu {
        usage_usec: value("usage_usec"),
        user_usec: value("user_usec"),
        system_usec: value("system_usec"),
        nr_periods: value("nr_periods"),
        nr_throttled: value("nr_throttled"),
        throttled_usec: value("throttled_usec"),
        nr_bursts: value("nr_bursts"),
        burst_usec: value("burst_usec"),
    };

    let text = fs::read_to_string(dir.join("memory.stat"))?;
    let fields = parse_flat_keyed(&text);
    let value = |key: &str| fields.get(key).copied().unwrap_or_default();
    let memory = Memory {
        anon: value("anon"),
        file: value("file"),
        kernel_stack: value("kernel_stack"),
        slab: value("slab"),
        sock: value("sock"),
        shmem: value("shmem"),
        file_mapped: value("file_mapped"),
        file_dirty: value("file_dirty"),
        file_writeback: value("file_writeback"),
        anon_thp: value("anon_thp"),
        inactive_anon: value("inactive_anon"),
        active_anon: value("active_anon"),
        inactive_file: value("inactive_file"),
        active_file: value("active_file"),
        unevictable: value("unevictable"),
        slab_reclaimable: value("slab_reclaimable"),
        slab_unreclaimable: value("slab_unreclaimable"),
        pgfault: value("pgfault"),
        pgmajfault: value("pgmajfault"),
        workingset_refault: value("workingset_refault"),
        workingset_activate: value("workingset_activate"),
        workingset_nodereclaim: value("workingset_nodereclaim"),
        pgrefill: value("pgrefill"),
        pgscan: value("pgscan"),
        pgsteal: value("pgsteal"),
        pgactivate: value("pgactivate"),
        pgdeactivate: value("pgdeactivate"),
        pglazyfree: value("pglazyfree"),
        pglazyfreed: value("pglazyfreed"),
        thp_fault_alloc: value("thp_fault_alloc"),
        thp_collapse_alloc: value("thp_collapse_alloc"),
        usage: number(dir, "memory.current")?,
        usage_limit: number(dir, "memory.max")?,
        // The WSL kernel may lack swap accounting or peak counters.
        swap_usage: number(dir, "memory.swap.current").unwrap_or_default(),
        swap_limit: number(dir, "memory.swap.max").unwrap_or_default(),
        max_usage: number(dir, "memory.peak").unwrap_or_default(),
        swap_max_usage: number(dir, "memory.swap.peak").unwrap_or_default(),
    };
    let pids = Pids {
        current: number(dir, "pids.current")?,
        limit: number(dir, "pids.max")?,
    };
    let io = Io {
        usage: fs::read_to_string(dir.join("io.stat"))?
            .lines()
            .filter_map(device)
            .collect(),
    };
    let metrics = Metrics {
        pids: Some(pids),
        cpu: Some(cpu),
        memory: Some(memory),
        io: Some(io),
        memory_events: Some(memory_events(dir)?),
    };
    Ok(Stats {
        stats: Some(wire::any("io.containerd.cgroups.v2.Metrics", metrics)),
    })
}

pub fn pids(dir: &Path) -> io::Result<Vec<u32>> {
    let mut result = Vec::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(path) = pending.pop() {
        let procs = match fs::read_to_string(path.join("cgroup.procs")) {
            Err(error) if path != dir && error.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        result.extend(procs.lines().filter_map(|line| line.parse::<u32>().ok()));
        for item in fs::read_dir(path)? {
            let item = item?;
            if item.file_type()?.is_dir() {
                pending.push(item.path());
            }
        }
        if result.len() > 262_144 || pending.len() > 65_536 {
            return Err(io::Error::other("too many processes or nested cgroups"));
        }
    }
    result.sort_unstable();
    result.dedup();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_preserve_units_unlimited_values_and_per_device_io() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for (file, value) in [
            (
                "cpu.stat",
                "user_usec 50\nusage_usec 71\nsystem_usec 21\nnr_throttled 2\n",
            ),
            ("pids.current", "4"),
            ("pids.max", "max\n"),
            ("memory.stat", "anon 4096\ninactive_file 1024\n"),
            ("memory.current", "8192"),
            ("memory.max", "65536"),
            ("memory.events", "oom 3\noom_kill 2\n"),
            (
                "io.stat",
                "8:2 wios=4 rbytes=1024 wbytes=512 rios=2 dbytes=0\n8:3 wbytes=1\n",
            ),
        ] {
            fs::write(dir.join(file), value).unwrap();
        }
        let stats = read(dir).unwrap().stats.unwrap();
        assert_eq!(stats.type_url, "io.containerd.cgroups.v2.Metrics");
        let value = Metrics::decode(stats.value.as_slice()).unwrap();
        assert_eq!(value.pids.unwrap().limit, u64::MAX);
        assert_eq!(value.cpu.unwrap().usage_usec, 71);
        let memory = value.memory.unwrap();
        assert_eq!(memory.usage, 8192);
        assert_eq!(memory.usage_limit, 65536);
        assert_eq!(memory.inactive_file, 1024);
        let devices = value.io.unwrap().usage;
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].rbytes, 1024);
        assert_eq!(devices[0].wios, 4);
        assert_eq!(devices[1].minor, 3);
        assert_eq!(oom_kills(dir).unwrap(), 2);
        fs::write(dir.join("memory.max"), "garbage").unwrap();
        assert!(read(dir).is_err());
    }

    #[test]
    fn lists_nested_cgroups_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("child")).unwrap();
        fs::write(dir.path().join("cgroup.procs"), "132\n71\n").unwrap();
        fs::write(dir.path().join("child/cgroup.procs"), "90\n71\n").unwrap();
        assert_eq!(pids(dir.path()).unwrap(), [71, 90, 132]);
    }
}
