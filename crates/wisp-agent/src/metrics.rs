//! The `metrics` request (GH-41): `/wisp`, every container cgroup and the VM's memory and load
//! in one pass over a few small files, instead of one Docker stats stream per container.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

use serde::Deserialize;
use wisp_agent_proto::{
    CgroupMemory, CgroupMetrics, ContainerMetrics, IoBytes, Metrics, NetBytes, VmMetrics,
    daemon::DATA_ROOT,
};

use crate::{
    cgroup::{CONTAINERS, CgroupError, WISP, parse_flat_keyed, read_to_string, read_u64},
    meminfo,
};

const CONTAINER_ID_LEN: usize = 64;

#[derive(Debug)]
pub struct MetricsReader {
    cgroup_root: PathBuf,
    proc: PathBuf,
    cpu_online: PathBuf,
    docker_containers: PathBuf,
    started: Instant,
    names: HashMap<String, CachedName>,
}

#[derive(Debug)]
struct CachedName {
    modified: Option<SystemTime>,
    name: Option<String>,
}

impl MetricsReader {
    pub fn new(cgroup_root: &Path) -> Self {
        Self::with_paths(
            cgroup_root,
            Path::new("/proc"),
            Path::new("/sys/devices/system/cpu/online"),
            &Path::new(DATA_ROOT).join("containers"),
        )
    }

    pub fn with_paths(
        cgroup_root: &Path,
        proc: &Path,
        cpu_online: &Path,
        docker_containers: &Path,
    ) -> Self {
        Self {
            cgroup_root: cgroup_root.to_path_buf(),
            proc: proc.to_path_buf(),
            cpu_online: cpu_online.to_path_buf(),
            docker_containers: docker_containers.to_path_buf(),
            started: Instant::now(),
            names: HashMap::new(),
        }
    }

    /// Fails only when `/wisp` cannot be read; a container that exits while it is read is
    /// left out.
    pub fn read(&mut self) -> Result<Metrics, CgroupError> {
        let at_usec = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let engine = read_cgroup(&self.cgroup_root.join(WISP))?;
        let containers = self.containers();
        Ok(Metrics {
            at_usec,
            vm: self.vm(),
            engine,
            containers,
        })
    }

    fn vm(&self) -> VmMetrics {
        let meminfo = fs::read_to_string(self.proc.join("meminfo")).unwrap_or_default();
        VmMetrics {
            mem_total: meminfo::mem_total(&meminfo).unwrap_or(0),
            mem_available: meminfo::mem_available(&meminfo).unwrap_or(0),
            cpus: fs::read_to_string(&self.cpu_online)
                .ok()
                .and_then(|text| count_cpus(&text))
                .unwrap_or(0),
            load: fs::read_to_string(self.proc.join("loadavg"))
                .ok()
                .and_then(|text| parse_loadavg(&text))
                .unwrap_or_default(),
        }
    }

    fn containers(&mut self) -> Vec<ContainerMetrics> {
        let dir = self.cgroup_root.join(CONTAINERS);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut containers: Vec<ContainerMetrics> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_container_id(name))
            .filter_map(|id| {
                let cgroup = dir.join(&id);
                let usage = read_cgroup(&cgroup).ok()?;
                Some(ContainerMetrics {
                    name: self.name(&id),
                    net: self.net(&cgroup),
                    id,
                    usage,
                })
            })
            .collect();
        containers.sort_by(|a, b| a.id.cmp(&b.id));
        self.names
            .retain(|id, _| containers.binary_search_by(|c| c.id.cmp(id)).is_ok());
        containers
    }

    /// dockerd rewrites `config.v2.json` atomically, so the name is re-read only when the
    /// file changed (a rename).
    fn name(&mut self, id: &str) -> Option<String> {
        let path = self.docker_containers.join(id).join("config.v2.json");
        let modified = fs::metadata(&path).and_then(|m| m.modified()).ok();
        if let Some(cached) = self.names.get(id)
            && cached.modified == modified
            && modified.is_some()
        {
            return cached.name.clone();
        }
        let name = fs::read(&path)
            .ok()
            .and_then(|bytes| container_name(&bytes));
        self.names.insert(
            id.to_owned(),
            CachedName {
                modified,
                name: name.clone(),
            },
        );
        name
    }

    fn net(&self, cgroup: &Path) -> Option<NetBytes> {
        let procs = fs::read_to_string(cgroup.join("cgroup.procs")).ok()?;
        let pid: u32 = procs.lines().next()?.trim().parse().ok()?;
        let process = self.proc.join(pid.to_string());
        if let (Ok(theirs), Ok(ours)) = (
            fs::read_link(process.join("ns/net")),
            fs::read_link(self.proc.join("self/ns/net")),
        ) && theirs == ours
        {
            return None;
        }
        parse_net_dev(&fs::read_to_string(process.join("net/dev")).ok()?)
    }
}

fn read_cgroup(dir: &Path) -> Result<CgroupMetrics, CgroupError> {
    let stat = read_to_string(&dir.join("memory.stat"))?;
    let stat = parse_flat_keyed(&stat);
    let max = read_to_string(&dir.join("memory.max"))?;
    let cpu = read_to_string(&dir.join("cpu.stat"))?;
    let io = fs::read_to_string(dir.join("io.stat")).unwrap_or_default();
    Ok(CgroupMetrics {
        memory: CgroupMemory {
            current: read_u64(&dir.join("memory.current"))?,
            max: max.trim().parse().ok(),
            anon: stat.get("anon").copied().unwrap_or(0),
            file: stat.get("file").copied().unwrap_or(0),
            inactive_file: stat.get("inactive_file").copied().unwrap_or(0),
        },
        cpu_usage_usec: parse_flat_keyed(&cpu)
            .get("usage_usec")
            .copied()
            .unwrap_or(0),
        io: parse_io_stat(&io),
        pids: read_u64(&dir.join("pids.current")).unwrap_or(0),
        cgroup_id: cgroup_id(dir),
    })
}

#[cfg(unix)]
fn cgroup_id(dir: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;

    fs::metadata(dir).ok().map(|m| m.ino())
}

#[cfg(not(unix))]
fn cgroup_id(_dir: &Path) -> Option<u64> {
    None
}

fn is_container_id(name: &str) -> bool {
    name.len() == CONTAINER_ID_LEN && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Sums `rbytes` and `wbytes` over the devices of an `io.stat`, as `docker stats` does.
pub fn parse_io_stat(text: &str) -> IoBytes {
    let mut io = IoBytes::default();
    for field in text.split_whitespace() {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        let Ok(value) = value.parse::<u64>() else {
            continue;
        };
        match key {
            "rbytes" => io.read = io.read.saturating_add(value),
            "wbytes" => io.write = io.write.saturating_add(value),
            _ => {}
        }
    }
    io
}

/// Received and sent bytes over all interfaces of a `/proc/<pid>/net/dev` except `lo`.
pub fn parse_net_dev(text: &str) -> Option<NetBytes> {
    let mut net = NetBytes::default();
    let mut interfaces = 0;
    for line in text.lines() {
        let Some((name, counters)) = line.split_once(':') else {
            continue;
        };
        if name.trim() == "lo" {
            continue;
        }
        let counters: Vec<u64> = counters
            .split_whitespace()
            .map_while(|n| n.parse().ok())
            .collect();
        let (Some(rx), Some(tx)) = (counters.first(), counters.get(8)) else {
            continue;
        };
        net.rx = net.rx.saturating_add(*rx);
        net.tx = net.tx.saturating_add(*tx);
        interfaces += 1;
    }
    (interfaces > 0).then_some(net)
}

pub fn parse_loadavg(text: &str) -> Option<[f64; 3]> {
    let mut fields = text.split_whitespace().map(|f| f.parse::<f64>().ok());
    Some([fields.next()??, fields.next()??, fields.next()??])
}

/// Counts a CPU list such as `0-7,9,12-13`.
pub fn count_cpus(list: &str) -> Option<u32> {
    let mut count = 0u32;
    for range in list.trim().split(',').filter(|r| !r.is_empty()) {
        let (first, last) = match range.split_once('-') {
            Some((first, last)) => (first.parse::<u32>().ok()?, last.parse::<u32>().ok()?),
            None => {
                let cpu = range.parse::<u32>().ok()?;
                (cpu, cpu)
            }
        };
        count = count.checked_add(last.checked_sub(first)?.checked_add(1)?)?;
    }
    (count > 0).then_some(count)
}

pub fn container_name(config_v2: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(rename = "Name")]
        name: String,
    }
    let config: Config = serde_json::from_slice(config_v2).ok()?;
    let name = config.name.trim_start_matches('/');
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "4f1c2e8a9b0d3c5e7f6a1b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3e4f5a6";

    fn write_cgroup(dir: &Path, current: u64, usage_usec: u64) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("memory.current"), format!("{current}\n")).unwrap();
        fs::write(dir.join("memory.max"), "max\n").unwrap();
        fs::write(
            dir.join("memory.stat"),
            "anon 4096\nfile 8192\nkernel 100\ninactive_file 2048\nactive_file 6144\n",
        )
        .unwrap();
        fs::write(
            dir.join("cpu.stat"),
            format!("usage_usec {usage_usec}\nuser_usec 1\nsystem_usec 2\n"),
        )
        .unwrap();
        fs::write(
            dir.join("io.stat"),
            "8:16 rbytes=1000 wbytes=200 rios=3 wios=4 dbytes=0 dios=0\n\
             8:32 rbytes=24 wbytes=56 rios=1 wios=1 dbytes=0 dios=0\n",
        )
        .unwrap();
        fs::write(dir.join("pids.current"), "3\n").unwrap();
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        reader: MetricsReader,
        root: PathBuf,
        docker: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cgroup");
        let proc = dir.path().join("proc");
        let docker = dir.path().join("docker");
        write_cgroup(&root.join(WISP), 300 << 20, 9_000_000);
        write_cgroup(&root.join(CONTAINERS).join(ID), 64 << 20, 1_500_000);
        fs::create_dir_all(root.join(CONTAINERS).join("buildkit")).unwrap();
        fs::write(
            root.join(CONTAINERS).join(ID).join("cgroup.procs"),
            "4242\n",
        )
        .unwrap();
        fs::create_dir_all(proc.join("4242/net")).unwrap();
        fs::write(
            proc.join("4242/net/dev"),
            "Inter-|   Receive |  Transmit\n face |bytes packets|bytes packets\n\
                 lo:  500 5 0 0 0 0 0 0  500 5 0 0 0 0 0 0\n\
               eth0: 1296 16 0 0 0 0 0 0  648 8 0 0 0 0 0 0\n",
        )
        .unwrap();
        fs::write(
            proc.join("meminfo"),
            "MemTotal: 8000000 kB\nMemFree: 1 kB\nMemAvailable: 6000000 kB\n",
        )
        .unwrap();
        fs::write(proc.join("loadavg"), "0.52 0.25 0.10 2/345 6789\n").unwrap();
        fs::write(dir.path().join("online"), "0-7\n").unwrap();
        fs::create_dir_all(docker.join(ID)).unwrap();
        fs::write(
            docker.join(ID).join("config.v2.json"),
            r#"{"ID":"x","Name":"/web","State":{"Running":true}}"#,
        )
        .unwrap();
        let reader = MetricsReader::with_paths(&root, &proc, &dir.path().join("online"), &docker);
        Fixture {
            _dir: dir,
            reader,
            root,
            docker,
        }
    }

    #[test]
    fn reads_the_engine_the_containers_and_the_vm() {
        let mut f = fixture();
        let metrics = f.reader.read().unwrap();
        assert_eq!(metrics.engine.memory.current, 300 << 20);
        assert_eq!(metrics.engine.memory.max, None);
        assert_eq!(metrics.engine.memory.anon, 4096);
        assert_eq!(metrics.engine.memory.inactive_file, 2048);
        assert_eq!(metrics.engine.cpu_usage_usec, 9_000_000);
        assert_eq!(
            metrics.engine.io,
            IoBytes {
                read: 1024,
                write: 256,
            },
        );
        assert_eq!(metrics.engine.pids, 3);
        assert_eq!(metrics.vm.mem_total, 8_000_000 * 1024);
        assert_eq!(metrics.vm.mem_available, 6_000_000 * 1024);
        assert_eq!(metrics.vm.cpus, 8);
        assert_eq!(metrics.vm.load, [0.52, 0.25, 0.10]);

        assert_eq!(metrics.containers.len(), 1, "buildkit is no container");
        let container = &metrics.containers[0];
        assert_eq!(container.id, ID);
        assert_eq!(container.name.as_deref(), Some("web"));
        assert_eq!(container.usage.cpu_usage_usec, 1_500_000);
        assert_eq!(container.net, Some(NetBytes { rx: 1296, tx: 648 }));
        assert_eq!(container.usage.cgroup_id.is_some(), cfg!(unix));
    }

    #[cfg(unix)]
    #[test]
    fn a_recreated_cgroup_has_a_new_id() {
        let mut f = fixture();
        let dir = f.root.join(CONTAINERS).join(ID);
        let before = f.reader.read().unwrap().containers[0].usage.cgroup_id;
        let parked = f.root.join("parked");
        fs::rename(&dir, &parked).unwrap();
        write_cgroup(&dir, 64 << 20, 1_500_000);
        let after = f.reader.read().unwrap().containers[0].usage.cgroup_id;
        assert!(before.is_some() && after.is_some());
        assert_ne!(before, after, "a restarted container gets a new cgroup");
    }

    #[test]
    fn a_container_that_exits_while_read_is_left_out() {
        let mut f = fixture();
        fs::remove_file(f.root.join(CONTAINERS).join(ID).join("memory.stat")).unwrap();
        assert!(f.reader.read().unwrap().containers.is_empty());
        fs::remove_file(f.root.join(WISP).join("memory.current")).unwrap();
        assert!(
            f.reader.read().is_err(),
            "the engine's cgroup must be there",
        );
    }

    #[test]
    fn names_are_cached_until_the_config_changes() {
        let mut f = fixture();
        assert_eq!(
            f.reader.read().unwrap().containers[0].name.as_deref(),
            Some("web"),
        );
        let config = f.docker.join(ID).join("config.v2.json");
        fs::write(&config, r#"{"Name":"/api"}"#).unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&config)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_eq!(
            f.reader.read().unwrap().containers[0].name.as_deref(),
            Some("api"),
        );
        fs::remove_dir_all(f.root.join(CONTAINERS).join(ID)).unwrap();
        f.reader.read().unwrap();
        assert!(f.reader.names.is_empty(), "gone containers leave the cache");
    }

    #[test]
    fn parses_io_stat() {
        assert_eq!(parse_io_stat(""), IoBytes::default());
        assert_eq!(
            parse_io_stat("259:0 rbytes=10 wbytes=20 rios=1 wios=2\n259:1 rbytes=x wbytes=5\n"),
            IoBytes {
                read: 10,
                write: 25
            },
        );
    }

    #[test]
    fn parses_net_dev() {
        assert_eq!(parse_net_dev("lo: 1 2 3 4 5 6 7 8 9 10\n"), None);
        assert_eq!(parse_net_dev("eth0: 1 2\n"), None, "truncated");
        assert_eq!(
            parse_net_dev(
                "eth0: 100 1 0 0 0 0 0 0 50 1 0 0 0 0 0 0\neth1:7 1 0 0 0 0 0 0 3 1 0 0 0 0 0 0\n",
            ),
            Some(NetBytes { rx: 107, tx: 53 }),
        );
    }

    #[test]
    fn counts_cpu_lists() {
        assert_eq!(count_cpus("0-15\n"), Some(16));
        assert_eq!(count_cpus("0"), Some(1));
        assert_eq!(count_cpus("0-3,8,10-11"), Some(7));
        assert_eq!(count_cpus(""), None);
        assert_eq!(count_cpus("3-1"), None);
        assert_eq!(count_cpus("a-b"), None);
    }

    #[test]
    fn parses_loadavg_and_names() {
        assert_eq!(
            parse_loadavg("1.00 0.50 0.25 1/2 3"),
            Some([1.0, 0.5, 0.25]),
        );
        assert_eq!(parse_loadavg("1.00"), None);
        assert_eq!(
            container_name(br#"{"Name":"/db-1"}"#).as_deref(),
            Some("db-1"),
        );
        assert_eq!(container_name(br#"{"Name":""}"#), None);
        assert_eq!(container_name(b"{"), None);
    }
}
