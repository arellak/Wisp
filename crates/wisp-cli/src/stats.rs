use std::{fmt::Write as _, io::IsTerminal};

use anyhow::bail;
use wisp_core::{
    disk::DiskReport,
    metrics::{ContainerUsage, MetricsSample, ProcessUsage},
};
use wisp_ipc::{Client, ClientError, Event, Subscription, Topic};

use crate::{
    cli::StatsArgs,
    output::{Painter, Table, Tone, print},
    session::Session,
};

const SHORT_ID: usize = 12;
const CLEAR_SCREEN: &str = "\u{1b}[H\u{1b}[2J";

pub async fn run(session: &Session, args: &StatsArgs) -> anyhow::Result<()> {
    let client = session.connect_or_launch().await?;
    let mut samples = subscribe(&client).await?;
    let painter = Painter::ansi();
    let mut screen = Screen::default();
    let mut skipped = false;
    while let Some(sample) = next_sample(&mut samples).await {
        if args.no_stream {
            if !has_rates(&sample) && !skipped {
                skipped = true;
                continue;
            }
            if args.json {
                crate::output::print_json(&sample)?;
            } else {
                print(&render(&sample, None, painter));
            }
            return Ok(());
        }
        if args.json {
            print(&format!("{}\n", serde_json::to_string(&sample)?));
        } else {
            let text = render(&sample, screen.disk(&sample), painter);
            screen.show(&text);
        }
    }
    Err(ClientError::Disconnected.into())
}

pub async fn subscribe(client: &Client) -> anyhow::Result<Subscription> {
    let version = client.server().protocol_version;
    let needed = Topic::Metrics.since();
    if version < needed {
        bail!(
            "wispd {} (protocol {version}) does not publish metrics; it needs protocol \
             {needed}. Restart wispd after updating Wisp.",
            client.server().server.version,
        );
    }
    Ok(client.subscribe(Topic::Metrics).await?)
}

pub async fn next_sample(samples: &mut Subscription) -> Option<MetricsSample> {
    loop {
        if let Event::Metrics(sample) = samples.recv().await? {
            return Some(*sample);
        }
    }
}

/// The first sample after collection starts has no CPU rates yet.
pub fn has_rates(sample: &MetricsSample) -> bool {
    sample
        .host
        .wispd
        .is_none_or(|wispd| wispd.cpu_percent.is_some())
}

/// Redraws in place on a terminal; elsewhere each sample follows the last one.
#[derive(Debug, Default)]
pub struct Screen {
    disk: Option<DiskReport>,
    drawn: bool,
}

impl Screen {
    /// The disk is only in every 15th sample; keep showing the last one.
    pub fn disk(&mut self, sample: &MetricsSample) -> Option<&DiskReport> {
        if sample.engine.is_none() {
            self.disk = None;
        }
        if let Some(disk) = &sample.disk {
            self.disk = Some(disk.clone());
        }
        self.disk.as_ref()
    }

    pub fn show(&mut self, text: &str) {
        if std::io::stdout().is_terminal() {
            print(&format!("{CLEAR_SCREEN}{text}"));
        } else if self.drawn {
            print(&format!("\n{text}"));
        } else {
            print(text);
        }
        self.drawn = true;
    }
}

/// One decimal in the largest unit, like `docker stats`; `ByteSize` would print exact values
/// such as `26112KiB`.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let text = format!("{value:.1}");
    format!("{}{}", text.trim_end_matches(".0"), UNITS[unit])
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "--".to_owned(), |v| format!("{v:.2}%"))
}

fn process_line(usage: &ProcessUsage) -> String {
    format!(
        "{} memory, {} CPU",
        size(usage.working_set),
        percent(usage.cpu_percent),
    )
}

/// The host, VM, engine and disk rows, also used by `wisp status --watch`.
pub fn summary_rows(
    table: &mut Table,
    sample: &MetricsSample,
    disk: Option<&DiskReport>,
    painter: Painter,
) {
    if let Some(wispd) = &sample.host.wispd {
        table.row("wispd", process_line(wispd));
    }
    if let Some(vmmem) = &sample.host.vmmem {
        table.row(
            "vmmemWSL",
            format!(
                "{} {}",
                process_line(vmmem),
                painter.paint(Tone::Dim, "(the WSL VM, shared with other distros)"),
            ),
        );
    }
    if let Some(vm) = &sample.vm {
        table.row(
            "VM",
            format!(
                "{} CPUs, {} of {} available, load {:.2} {:.2} {:.2}",
                vm.cpus,
                size(vm.mem_available),
                size(vm.mem_total),
                vm.load[0],
                vm.load[1],
                vm.load[2],
            ),
        );
    }
    match &sample.engine {
        Some(engine) => {
            let memory = match engine.memory.max {
                Some(max) => format!("{} of {}", size(engine.memory.used), size(max)),
                None => format!("{} (no limit)", size(engine.memory.used)),
            };
            table.row(
                "engine",
                format!(
                    "{memory}, {} CPU, {} PIDs {}",
                    percent(engine.cpu_percent),
                    engine.pids,
                    painter.paint(
                        Tone::Dim,
                        &format!(
                            "(cgroup {}: {} anon, {} cache)",
                            size(engine.memory.current),
                            size(engine.memory.anon),
                            size(engine.memory.file),
                        ),
                    ),
                ),
            );
        }
        None => {
            table.row("engine", painter.paint(Tone::Dim, "not running"));
        }
    }
    if let Some(disk) = disk {
        let mut parts = Vec::new();
        if let Some(vhdx) = &disk.vhdx {
            parts.push(format!("{} on the host", size(vhdx.allocated_bytes)));
        }
        if let Some(fs) = &disk.filesystem {
            parts.push(format!(
                "{} of {} used inside",
                size(fs.used_bytes),
                size(fs.total_bytes),
            ));
        }
        if !parts.is_empty() {
            table.row("disk", parts.join(", "));
        }
    }
}

pub fn render(sample: &MetricsSample, disk: Option<&DiskReport>, painter: Painter) -> String {
    let mut table = Table::default();
    summary_rows(&mut table, sample, disk, painter);
    let mut out = table.render(painter);
    if sample.engine.is_some() {
        out.push('\n');
        out.push_str(&container_table(sample, painter));
    }
    out
}

fn container_row(container: &ContainerUsage, vm_memory: Option<u64>) -> Vec<String> {
    let limit = container.memory.max.or(vm_memory);
    let memory_percent = limit
        .filter(|&limit| limit > 0)
        .map(|limit| container.memory.used as f64 * 100.0 / limit as f64);
    let net = container.net.map_or_else(
        || "--".to_owned(),
        |net| format!("{} / {}", size(net.rx_bytes), size(net.tx_bytes)),
    );
    vec![
        container.id.chars().take(SHORT_ID).collect(),
        container.name.clone().unwrap_or_default(),
        percent(container.cpu_percent),
        match limit {
            Some(limit) => format!("{} / {}", size(container.memory.used), size(limit)),
            None => size(container.memory.used),
        },
        percent(memory_percent),
        net,
        format!(
            "{} / {}",
            size(container.block_io.read_bytes),
            size(container.block_io.write_bytes),
        ),
        container.pids.to_string(),
    ]
}

pub fn container_table(sample: &MetricsSample, painter: Painter) -> String {
    let header = [
        "CONTAINER ID",
        "NAME",
        "CPU %",
        "MEM USAGE / LIMIT",
        "MEM %",
        "NET I/O",
        "BLOCK I/O",
        "PIDS",
    ];
    let vm_memory = sample.vm.map(|vm| vm.mem_total);
    let rows: Vec<Vec<String>> = sample
        .containers
        .iter()
        .map(|c| container_row(c, vm_memory))
        .collect();
    let widths: Vec<usize> = header
        .iter()
        .enumerate()
        .map(|(i, title)| {
            rows.iter()
                .map(|row| row[i].chars().count())
                .chain([title.len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    let line = |cells: Vec<String>| {
        let mut text = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i + 1 == cells.len() {
                text.push_str(cell);
            } else {
                let _ = write!(text, "{cell:width$}   ", width = widths[i]);
            }
        }
        text
    };
    let titles = line(header.iter().map(|t| (*t).to_owned()).collect());
    let _ = writeln!(out, "{}", painter.paint(Tone::Bold, &titles));
    for row in rows {
        let _ = writeln!(out, "{}", line(row));
    }
    if sample.containers.is_empty() {
        let _ = writeln!(out, "{}", painter.paint(Tone::Dim, "no running containers"));
    }
    out
}

#[cfg(test)]
mod tests {
    use wisp_core::{
        disk::{FilesystemUsage, VhdxUsage},
        metrics::{EngineUsage, HostUsage, IoTotals, MemoryUsage, NetTotals, VmUsage},
    };

    use super::*;

    const MIB: u64 = 1 << 20;

    fn sample() -> MetricsSample {
        MetricsSample {
            at: 1,
            host: HostUsage {
                wispd: Some(ProcessUsage {
                    working_set: 20 * MIB,
                    cpu_percent: Some(0.25),
                }),
                vmmem: Some(ProcessUsage {
                    working_set: 1 << 30,
                    cpu_percent: Some(3.5),
                }),
            },
            vm: Some(VmUsage {
                mem_total: 8 << 30,
                mem_available: 6 << 30,
                cpus: 8,
                load: [0.5, 0.25, 0.0],
            }),
            engine: Some(EngineUsage {
                memory: MemoryUsage::new(400 * MIB, 100 * MIB, Some(2 << 30), 250 * MIB, 150 * MIB),
                cpu_percent: Some(12.5),
                block_io: IoTotals::default(),
                pids: 34,
            }),
            containers: vec![
                ContainerUsage {
                    id: "4f1c2e8a9b0d3c5e7f6a".to_owned(),
                    name: Some("web".to_owned()),
                    memory: MemoryUsage::new(64 * MIB, 0, Some(256 * MIB), 64 * MIB, 0),
                    cpu_percent: Some(50.0),
                    block_io: IoTotals {
                        read_bytes: MIB,
                        write_bytes: 0,
                    },
                    net: Some(NetTotals {
                        rx_bytes: 2048,
                        tx_bytes: 1024,
                    }),
                    pids: 3,
                },
                ContainerUsage {
                    id: "99".to_owned(),
                    name: None,
                    memory: MemoryUsage::new(1 << 30, 0, None, 0, 0),
                    cpu_percent: None,
                    block_io: IoTotals::default(),
                    net: None,
                    pids: 1,
                },
            ],
            disk: None,
        }
    }

    #[test]
    fn renders_like_docker_stats() {
        let disk = DiskReport {
            vhdx: Some(VhdxUsage {
                path: "C:\\wisp\\ext4.vhdx".into(),
                logical_bytes: 10 << 30,
                allocated_bytes: 3 << 30,
                sparse: true,
            }),
            filesystem: Some(FilesystemUsage {
                total_bytes: 1 << 40,
                used_bytes: 2 << 30,
                available_bytes: 1 << 39,
            }),
            ..DiskReport::default()
        };
        assert_eq!(
            render(&sample(), Some(&disk), Painter::plain()),
            "wispd     20MiB memory, 0.25% CPU\n\
             vmmemWSL  1GiB memory, 3.50% CPU (the WSL VM, shared with other distros)\n\
             VM        8 CPUs, 6GiB of 8GiB available, load 0.50 0.25 0.00\n\
             engine    300MiB of 2GiB, 12.50% CPU, 34 PIDs (cgroup 400MiB: 250MiB anon, 150MiB cache)\n\
             disk      3GiB on the host, 2GiB of 1TiB used inside\n\
             \n\
             CONTAINER ID   NAME   CPU %    MEM USAGE / LIMIT   MEM %    NET I/O       BLOCK I/O   PIDS\n\
             4f1c2e8a9b0d   web    50.00%   64MiB / 256MiB      25.00%   2KiB / 1KiB   1MiB / 0B   3\n\
             99                    --       1GiB / 8GiB         12.50%   --            0B / 0B     1\n",
        );
    }

    #[test]
    fn a_stopped_engine_shows_only_the_host() {
        let stopped = MetricsSample {
            vm: None,
            engine: None,
            containers: Vec::new(),
            ..sample()
        };
        let text = render(&stopped, None, Painter::plain());
        assert!(text.ends_with("engine    not running\n"), "{text}");
        assert!(!text.contains("CONTAINER"));
    }

    #[test]
    fn sizes_have_one_decimal() {
        assert_eq!(size(512), "512B");
        assert_eq!(size(26_738_688), "25.5MiB");
        assert_eq!(size(1 << 30), "1GiB");
        assert_eq!(size(16_733_974_528), "15.6GiB");
    }

    #[test]
    fn the_first_sample_has_no_rates() {
        let mut first = sample();
        assert!(has_rates(&first));
        if let Some(wispd) = first.host.wispd.as_mut() {
            wispd.cpu_percent = None;
        }
        assert!(!has_rates(&first));
    }

    #[test]
    fn the_screen_keeps_the_last_disk_while_the_engine_runs() {
        let mut screen = Screen::default();
        let mut with_disk = sample();
        with_disk.disk = Some(DiskReport::default());
        assert!(screen.disk(&with_disk).is_some());
        assert!(screen.disk(&sample()).is_some());
        let stopped = MetricsSample {
            engine: None,
            ..sample()
        };
        assert!(screen.disk(&stopped).is_none());
    }
}
