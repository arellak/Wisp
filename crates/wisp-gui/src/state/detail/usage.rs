use std::{collections::VecDeque, fmt::Write};

use wisp_core::ByteSize;

use crate::{services::docker::detail::StatsSample, state::resources::format::size};

/// Samples kept for the sparklines: one minute at Docker's one sample per second.
pub const POINTS: usize = 60;
const HEIGHT: f64 = 100.0;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Point {
    cpu: f64,
    memory: f64,
    rx: f64,
    tx: f64,
    read: f64,
    write: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub title: &'static str,
    pub value: String,
    pub detail: String,
    /// Sparkline commands for a `Path` with a viewbox of `POINTS - 1` by 100.
    pub line: String,
    pub second_line: String,
}

/// The last minute of a container's stats, as `docker stats` computes them.
#[derive(Debug, Clone, Default)]
pub struct UsageHistory {
    points: VecDeque<Point>,
    last: Option<StatsSample>,
}

fn rate(now: u64, before: u64, seconds: f64) -> f64 {
    now.saturating_sub(before) as f64 / seconds
}

/// `cpu_delta / system_delta * online_cpus * 100`, as the docker CLI shows it.
pub fn cpu_percent(sample: &StatsSample) -> f64 {
    let cpu = sample.cpu_total.saturating_sub(sample.previous_cpu_total) as f64;
    let system = sample.system_cpu.saturating_sub(sample.previous_system_cpu) as f64;
    if sample.previous_system_cpu == 0 || system <= 0.0 {
        return 0.0;
    }
    cpu / system * f64::from(sample.online_cpus.max(1)) * 100.0
}

fn path(values: impl ExactSizeIterator<Item = f64>, max: f64) -> String {
    let offset = POINTS.saturating_sub(values.len());
    let mut out = String::new();
    for (i, value) in values.enumerate() {
        let y = HEIGHT - (value / max).clamp(0.0, 1.0) * HEIGHT;
        let command = if i == 0 { 'M' } else { 'L' };
        let _ = write!(out, "{command}{} {y:.1} ", offset + i);
    }
    out.trim_end().to_owned()
}

fn per_second(bytes: f64) -> String {
    format!("{}/s", size(bytes as i64))
}

fn total(bytes: u64) -> String {
    size(i64::try_from(bytes).unwrap_or(i64::MAX))
}

impl UsageHistory {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn push(&mut self, sample: StatsSample) {
        let seconds = match (self.last.and_then(|l| l.read), sample.read) {
            (Some(before), Some(now)) => {
                (now.secs - before.secs) as f64
                    + (f64::from(now.nanos) - f64::from(before.nanos)) / 1e9
            }
            _ => 0.0,
        };
        let point = match self.last {
            Some(last) if seconds > 0.0 => Point {
                cpu: cpu_percent(&sample),
                memory: sample.memory_used as f64,
                rx: rate(sample.net_rx, last.net_rx, seconds),
                tx: rate(sample.net_tx, last.net_tx, seconds),
                read: rate(sample.block_read, last.block_read, seconds),
                write: rate(sample.block_write, last.block_write, seconds),
            },
            _ => Point {
                cpu: cpu_percent(&sample),
                memory: sample.memory_used as f64,
                ..Point::default()
            },
        };
        self.points.push_back(point);
        if self.points.len() > POINTS {
            self.points.pop_front();
        }
        self.last = Some(sample);
    }

    fn max(&self, floor: f64, value: impl Fn(&Point) -> f64) -> f64 {
        self.points.iter().map(value).fold(floor, f64::max)
    }

    fn line(&self, max: f64, value: impl Fn(&Point) -> f64) -> String {
        path(self.points.iter().map(value), max)
    }

    pub fn tiles(&self) -> Vec<Tile> {
        let Some(last) = self.last else {
            return Vec::new();
        };
        let now = self.points.back().copied().unwrap_or_default();
        let cpu_max = self.max(5.0, |p| p.cpu);
        let memory_max = self.max(1.0, |p| p.memory);
        let net_max = self.max(1024.0, |p| p.rx.max(p.tx));
        let disk_max = self.max(1024.0, |p| p.read.max(p.write));
        let cpus = if last.online_cpus == 1 { "CPU" } else { "CPUs" };
        vec![
            Tile {
                title: "CPU",
                value: format!("{:.1}%", now.cpu),
                detail: format!(
                    "of {} {cpus}, {} processes",
                    last.online_cpus.max(1),
                    last.pids,
                ),
                line: self.line(cpu_max, |p| p.cpu),
                second_line: String::new(),
            },
            Tile {
                title: "Memory",
                value: ByteSize(last.memory_used).to_string(),
                detail: if last.memory_limit > 0 {
                    format!("of {}", ByteSize(last.memory_limit))
                } else {
                    String::new()
                },
                line: self.line(memory_max, |p| p.memory),
                second_line: String::new(),
            },
            Tile {
                title: "Network",
                value: format!(
                    "\u{2193} {}  \u{2191} {}",
                    per_second(now.rx),
                    per_second(now.tx),
                ),
                detail: format!(
                    "received {}, sent {}",
                    total(last.net_rx),
                    total(last.net_tx),
                ),
                line: self.line(net_max, |p| p.rx),
                second_line: self.line(net_max, |p| p.tx),
            },
            Tile {
                title: "Disk",
                value: format!(
                    "read {}  write {}",
                    per_second(now.read),
                    per_second(now.write),
                ),
                detail: format!(
                    "read {}, written {}",
                    total(last.block_read),
                    total(last.block_write),
                ),
                line: self.line(disk_max, |p| p.read),
                second_line: self.line(disk_max, |p| p.write),
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::timestamp::Timestamp;

    fn sample(second: i64, cpu: u64, rx: u64) -> StatsSample {
        StatsSample {
            read: Some(Timestamp {
                secs: 1_796_983_200 + second,
                nanos: 0,
            }),
            cpu_total: cpu,
            system_cpu: 1_000 * u64::try_from(second + 1).unwrap(),
            previous_cpu_total: cpu.saturating_sub(50),
            previous_system_cpu: 1_000 * u64::try_from(second).unwrap(),
            online_cpus: 2,
            memory_used: 50 << 20,
            memory_limit: 2 << 30,
            net_rx: rx,
            ..StatsSample::default()
        }
    }

    #[test]
    fn cpu_matches_docker_stats() {
        assert!((cpu_percent(&sample(1, 100, 0)) - 10.0).abs() < 1e-9);
        let first = StatsSample {
            previous_system_cpu: 0,
            ..sample(0, 100, 0)
        };
        assert_eq!(
            cpu_percent(&first),
            0.0,
            "the first sample has no previous one",
        );
    }

    #[test]
    fn rates_come_from_consecutive_samples() {
        let mut history = UsageHistory::default();
        history.push(sample(1, 100, 1_000));
        history.push(sample(3, 200, 5_000));
        let tiles = history.tiles();
        assert_eq!(tiles[0].value, "10.0%");
        assert_eq!(tiles[0].detail, "of 2 CPUs, 0 processes");
        assert_eq!(tiles[1].value, "50MiB");
        assert_eq!(tiles[1].detail, "of 2GiB");
        assert!(
            tiles[2].value.starts_with("\u{2193} 2.00kB/s"),
            "{}",
            tiles[2].value,
        );
        assert_eq!(tiles[2].line, "M58 100.0 L59 0.0");
    }

    #[test]
    fn keeps_one_minute() {
        let mut history = UsageHistory::default();
        for second in 0..200 {
            history.push(sample(second, 100, 0));
        }
        assert_eq!(history.points.len(), POINTS);
        assert!(history.tiles()[0].line.starts_with("M0 "));
        history.clear();
        assert!(history.tiles().is_empty());
    }
}
