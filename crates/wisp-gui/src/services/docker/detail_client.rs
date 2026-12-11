use bollard::{
    container::LogOutput,
    models::{ContainerInspectResponse, ContainerStatsResponse, PortMap},
    query_parameters::{InspectContainerOptions, LogsOptionsBuilder, StatsOptionsBuilder},
};
use futures_util::StreamExt;
use tracing::debug;

use super::{
    BollardApi,
    api::ApiError,
    detail::{
        ContainerInspect, DockerDetail, LogChunk, LogQuery, LogStream, MountKind, MountPoint,
        PublishedPort, StatsSample, StatsStream,
    },
};
use crate::state::{logs::LogSource, resources::Protocol, timestamp::Timestamp};

impl DockerDetail for BollardApi {
    async fn inspect_container(&self, id: &str) -> Result<ContainerInspect, ApiError> {
        debug!(id, "Docker API: inspect container");
        let inspect = self
            .docker
            .inspect_container(id, None::<InspectContainerOptions>)
            .await?;
        container_inspect(inspect)
    }

    fn logs(&self, id: &str, query: LogQuery) -> LogStream {
        debug!(id, ?query, "Docker API: follow container logs");
        let mut options = LogsOptionsBuilder::new()
            .follow(true)
            .stdout(true)
            .stderr(true)
            .timestamps(true)
            .tail(
                &query
                    .tail
                    .map_or_else(|| "all".to_owned(), |n| n.to_string()),
            );
        if let Some(since) = query.since {
            options = options.since(i32::try_from(since.secs).unwrap_or(i32::MAX));
        }
        let stream = self
            .docker
            .logs(id, Some(options.build()))
            .map(|output| output.map(log_chunk).map_err(ApiError::from));
        Box::pin(stream)
    }

    fn stats(&self, id: &str) -> StatsStream {
        debug!(id, "Docker API: stream container stats");
        let options = StatsOptionsBuilder::new().stream(true).build();
        let stream = self
            .docker
            .stats(id, Some(options))
            .map(|sample| sample.map(stats_sample).map_err(ApiError::from));
        Box::pin(stream)
    }
}

fn log_chunk(output: LogOutput) -> LogChunk {
    let (source, message) = match output {
        LogOutput::StdErr { message } => (LogSource::Stderr, message),
        LogOutput::StdOut { message }
        | LogOutput::Console { message }
        | LogOutput::StdIn { message } => (LogSource::Stdout, message),
    };
    LogChunk {
        source,
        bytes: message.to_vec(),
    }
}

pub fn container_inspect(inspect: ContainerInspectResponse) -> Result<ContainerInspect, ApiError> {
    let json = serde_json::to_value(&inspect)?;
    let env = inspect
        .config
        .and_then(|config| config.env)
        .unwrap_or_default();
    let mounts = inspect
        .mounts
        .unwrap_or_default()
        .into_iter()
        .map(|mount| MountPoint {
            kind: MountKind::parse(mount.typ.as_deref().unwrap_or_default()),
            name: mount.name.filter(|name| !name.is_empty()),
            source: mount.source.unwrap_or_default(),
            destination: mount.destination.unwrap_or_default(),
            read_only: mount.rw == Some(false),
        })
        .collect();
    let ports = inspect
        .network_settings
        .and_then(|settings| settings.ports)
        .map(published_ports)
        .unwrap_or_default();
    Ok(ContainerInspect {
        json,
        env,
        mounts,
        ports,
    })
}

/// `NetworkSettings.Ports`: `{"80/tcp": [{"HostIp": "0.0.0.0", "HostPort": "8080"}]}`, or `null`
/// for an exposed port that is not published.
fn published_ports(map: PortMap) -> Vec<PublishedPort> {
    let mut ports = Vec::new();
    for (key, bindings) in map {
        let (port, protocol) = key.split_once('/').unwrap_or((&key, "tcp"));
        let Ok(container_port) = port.parse() else {
            continue;
        };
        let protocol = match protocol {
            "udp" => Protocol::Udp,
            "sctp" => Protocol::Sctp,
            _ => Protocol::Tcp,
        };
        let bindings = bindings.unwrap_or_default();
        if bindings.is_empty() {
            ports.push(PublishedPort {
                container_port,
                protocol,
                host_ip: None,
                host_port: None,
            });
        }
        for binding in bindings {
            ports.push(PublishedPort {
                container_port,
                protocol,
                host_ip: binding.host_ip.filter(|ip| !ip.is_empty()),
                host_port: binding.host_port.and_then(|port| port.parse().ok()),
            });
        }
    }
    ports.sort();
    ports.dedup();
    ports
}

fn stats_sample(stats: ContainerStatsResponse) -> StatsSample {
    let cpu = stats.cpu_stats.unwrap_or_default();
    let previous = stats.precpu_stats.unwrap_or_default();
    let memory = stats.memory_stats.unwrap_or_default();
    let cache = memory.stats.as_ref().and_then(|detail| {
        ["inactive_file", "total_inactive_file", "cache"]
            .iter()
            .find_map(|key| detail.get(*key).copied())
    });
    let usage = memory.usage.unwrap_or_default();
    let (net_rx, net_tx) =
        stats
            .networks
            .unwrap_or_default()
            .values()
            .fold((0, 0), |(rx, tx), net| {
                (
                    rx + net.rx_bytes.unwrap_or_default(),
                    tx + net.tx_bytes.unwrap_or_default(),
                )
            });
    let (block_read, block_write) = stats
        .blkio_stats
        .and_then(|blkio| blkio.io_service_bytes_recursive)
        .unwrap_or_default()
        .iter()
        .fold((0, 0), |(read, write), entry| {
            let value = entry.value.unwrap_or_default();
            match entry.op.as_deref().map(str::to_ascii_lowercase).as_deref() {
                Some("read") => (read + value, write),
                Some("write") => (read, write + value),
                _ => (read, write),
            }
        });
    let online_cpus = cpu.online_cpus.unwrap_or_else(|| {
        cpu.cpu_usage
            .as_ref()
            .and_then(|usage| usage.percpu_usage.as_ref())
            .map_or(1, |per_cpu| u32::try_from(per_cpu.len()).unwrap_or(1))
    });
    StatsSample {
        read: stats.read.as_deref().and_then(Timestamp::parse),
        cpu_total: cpu
            .cpu_usage
            .and_then(|u| u.total_usage)
            .unwrap_or_default(),
        system_cpu: cpu.system_cpu_usage.unwrap_or_default(),
        previous_cpu_total: previous
            .cpu_usage
            .and_then(|u| u.total_usage)
            .unwrap_or_default(),
        previous_system_cpu: previous.system_cpu_usage.unwrap_or_default(),
        online_cpus,
        memory_used: cache.map_or(usage, |cache| usage.saturating_sub(cache)),
        memory_limit: memory.limit.unwrap_or_default(),
        net_rx,
        net_tx,
        block_read,
        block_write,
        pids: stats
            .pids_stats
            .and_then(|pids| pids.current)
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_env_mounts_and_published_ports() {
        let inspect: ContainerInspectResponse = serde_json::from_value(json!({
            "Id": "abc",
            "Config": {"Env": ["PATH=/usr/bin", "DB_PASSWORD=hunter2"], "Tty": false},
            "Mounts": [
                {"Type": "bind", "Source": "/mnt/c/src", "Destination": "/app", "RW": true},
                {"Type": "volume", "Name": "data", "Source": "/var/lib/docker/volumes/data/_data",
                 "Destination": "/data", "RW": false},
            ],
            "NetworkSettings": {"Ports": {
                "80/tcp": [{"HostIp": "0.0.0.0", "HostPort": "8080"}, {"HostIp": "::", "HostPort": "8080"}],
                "53/udp": null,
            }},
        }))
        .unwrap();
        let detail = container_inspect(inspect).unwrap();
        assert_eq!(detail.json["Id"], "abc");
        assert_eq!(detail.env.len(), 2);
        assert_eq!(detail.mounts[0].kind, MountKind::Bind);
        assert!(!detail.mounts[0].read_only);
        assert_eq!(detail.mounts[1].name.as_deref(), Some("data"));
        assert!(detail.mounts[1].read_only);
        assert_eq!(
            detail.ports,
            [
                PublishedPort {
                    container_port: 53,
                    protocol: Protocol::Udp,
                    host_ip: None,
                    host_port: None,
                },
                PublishedPort {
                    container_port: 80,
                    protocol: Protocol::Tcp,
                    host_ip: Some("0.0.0.0".to_owned()),
                    host_port: Some(8080),
                },
                PublishedPort {
                    container_port: 80,
                    protocol: Protocol::Tcp,
                    host_ip: Some("::".to_owned()),
                    host_port: Some(8080),
                },
            ],
        );
    }

    #[test]
    fn stats_subtract_the_page_cache_and_sum_networks_and_disks() {
        let stats: ContainerStatsResponse = serde_json::from_value(json!({
            "read": "2026-12-11T10:00:02Z",
            "cpu_stats": {"cpu_usage": {"total_usage": 400}, "system_cpu_usage": 2000, "online_cpus": 4},
            "precpu_stats": {"cpu_usage": {"total_usage": 300}, "system_cpu_usage": 1000},
            "memory_stats": {"usage": 1000, "limit": 4000, "stats": {"inactive_file": 200}},
            "networks": {"eth0": {"rx_bytes": 10, "tx_bytes": 20}, "eth1": {"rx_bytes": 1, "tx_bytes": 2}},
            "blkio_stats": {"io_service_bytes_recursive": [
                {"op": "read", "value": 5}, {"op": "Write", "value": 7}, {"op": "sync", "value": 9},
            ]},
            "pids_stats": {"current": 3},
        }))
        .unwrap();
        let sample = stats_sample(stats);
        assert_eq!(sample.memory_used, 800);
        assert_eq!((sample.net_rx, sample.net_tx), (11, 22));
        assert_eq!((sample.block_read, sample.block_write), (5, 7));
        assert_eq!(sample.online_cpus, 4);
        assert_eq!(sample.pids, 3);
        assert_eq!(sample.read.map(|r| r.secs), Some(1_796_983_202));
    }
}
