use std::{cell::RefCell, collections::VecDeque, fmt::Write};

use slint::{Model, ModelNotify, ModelTracker};
use wisp_core::{
    ByteSize,
    disk::{DiskReport, DiskWarning},
    metrics::{MetricsSample, RecentDisk},
};

use crate::ui::{DiskSummary, FooterStats, StatTile};

/// Five minutes at wispd's one sample per 2 s, as much as `get_metrics` returns.
pub const POINTS: usize = 150;
const HEIGHT: f64 = 100.0;
const CPU_FLOOR: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Point {
    at: u64,
    memory: Option<u64>,
    cpu: Option<f64>,
    vmmem: Option<u64>,
}

impl Point {
    fn of(sample: &MetricsSample) -> Self {
        Self {
            at: sample.at,
            memory: sample.engine.map(|engine| engine.memory.current),
            cpu: sample.engine.and_then(|engine| engine.cpu_percent),
            vmmem: sample.host.vmmem.map(|usage| usage.working_set),
        }
    }
}

/// The dashboard's charts: the last five minutes of wispd's `metrics` topic.
#[derive(Debug, Clone, Default)]
pub struct MetricsHistory {
    points: VecDeque<Point>,
    latest: Option<MetricsSample>,
    disk: RecentDisk,
}

pub fn size(bytes: u64) -> String {
    ByteSize(bytes).approx()
}

/// Like `wisp stats`: percent of one core, two decimals.
pub fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "--".to_owned(), |v| format!("{v:.2}%"))
}

fn path(values: impl Iterator<Item = Option<f64>>, len: usize, max: f64) -> String {
    let offset = POINTS.saturating_sub(len);
    let mut out = String::new();
    let mut pen_down = false;
    for (i, value) in values.enumerate() {
        let Some(value) = value else {
            pen_down = false;
            continue;
        };
        let y = HEIGHT - (value / max).clamp(0.0, 1.0) * HEIGHT;
        let command = if pen_down { 'L' } else { 'M' };
        let _ = write!(out, "{command}{} {y:.1} ", offset + i);
        pen_down = true;
    }
    out.trim_end().to_owned()
}

impl MetricsHistory {
    pub fn replace(&mut self, samples: Vec<MetricsSample>) {
        *self = Self::default();
        for sample in samples {
            self.push(sample);
        }
        // History can predate a disconnect or a new engine. Only subscription
        // events supply live values, even when the last history point overlaps.
        self.clear_live();
    }

    pub fn clear_live(&mut self) {
        self.latest = None;
        self.disk = RecentDisk::default();
    }

    /// The first live event may also be the last point in the history.
    pub fn push(&mut self, sample: MetricsSample) -> bool {
        if let Some(last) = self.points.back() {
            if sample.at < last.at || (sample.at == last.at && self.latest.is_some()) {
                return false;
            }
            if sample.at == last.at {
                self.points.pop_back();
            }
        }
        self.points.push_back(Point::of(&sample));
        if self.points.len() > POINTS {
            self.points.pop_front();
        }
        self.disk.update(&sample);
        self.latest = Some(sample);
        true
    }

    pub fn latest(&self) -> Option<&MetricsSample> {
        self.latest.as_ref()
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    fn line(&self, max: f64, value: impl Fn(&Point) -> Option<f64>) -> String {
        path(self.points.iter().map(value), self.points.len(), max)
    }

    fn peak(&self, value: impl Fn(&Point) -> Option<f64>) -> f64 {
        self.points.iter().filter_map(value).fold(0.0, f64::max)
    }

    pub fn memory(&self) -> StatTile {
        let engine = self.latest.as_ref().and_then(|sample| sample.engine);
        let memory = |p: &Point| p.memory.map(|bytes| bytes as f64);
        let mut title = "Engine memory".to_owned();
        let (value, detail, scale) = match engine {
            Some(engine) => {
                let limit = engine.memory.max;
                match limit {
                    Some(max) => {
                        let _ = write!(title, " · {} limit", size(max));
                    }
                    None => title.push_str(" · no limit"),
                }
                let detail = format!(
                    "{} anon · {} file\n{} excl. inactive cache",
                    size(engine.memory.anon),
                    size(engine.memory.file),
                    size(engine.memory.used),
                );
                let scale = limit.map_or_else(|| self.peak(memory), |max| max as f64);
                (size(engine.memory.current), detail, scale)
            }
            None => (
                "--".to_owned(),
                "Engine metrics unavailable".to_owned(),
                self.peak(memory),
            ),
        };
        StatTile {
            title: title.into(),
            value: value.into(),
            detail: detail.into(),
            line: self.line(scale.max(1.0), memory).into(),
            second_line: "".into(),
        }
    }

    pub fn cpu(&self) -> StatTile {
        let latest = self.latest.as_ref();
        let current = latest
            .and_then(|sample| sample.engine)
            .and_then(|engine| engine.cpu_percent);
        let scale = match latest.and_then(|sample| sample.vm) {
            Some(vm) if vm.cpus > 1 => format!("100% = 1 of {} cores", vm.cpus),
            _ => "100% = one core".to_owned(),
        };
        StatTile {
            title: "Engine CPU".into(),
            value: percent(current).into(),
            detail: format!("{scale}\nIncludes engine services").into(),
            line: self
                .line(self.peak(|p| p.cpu).max(CPU_FLOOR), |p| p.cpu)
                .into(),
            second_line: "".into(),
        }
    }

    pub fn host(&self) -> StatTile {
        let host = self.latest.as_ref().map(|sample| sample.host);
        let vmmem = host.and_then(|host| host.vmmem);
        let wispd = host.and_then(|host| host.wispd);
        let mut detail = match self.latest.as_ref().and_then(|sample| sample.vm) {
            Some(vm) => format!("{} shared by all distros", size(vm.mem_total)),
            None => "Shared with other distros".to_owned(),
        };
        if let Some(wispd) = wispd {
            let _ = write!(
                detail,
                "\nwispd uses {} separately",
                size(wispd.working_set),
            );
        }
        let vm = |p: &Point| p.vmmem.map(|bytes| bytes as f64);
        StatTile {
            title: "WSL VM on Windows".into(),
            value: vmmem
                .map_or_else(|| "--".to_owned(), |usage| size(usage.working_set))
                .into(),
            detail: detail.into(),
            line: self.line(self.peak(vm).max(1.0), vm).into(),
            second_line: "".into(),
        }
    }

    /// The status bar's short values: engine memory, CPU and the disk's use.
    pub fn footer(&self) -> FooterStats {
        let engine = self.latest.as_ref().and_then(|sample| sample.engine);
        let disk = self
            .disk
            .report()
            .and_then(|report| report.filesystem.as_ref());
        FooterStats {
            known: engine.is_some(),
            memory: engine
                .map_or_else(
                    || "--".to_owned(),
                    |engine| format!("{} incl. cache", size(engine.memory.current)),
                )
                .into(),
            cpu: engine
                .and_then(|engine| engine.cpu_percent)
                .map_or_else(|| "--".to_owned(), |cpu| format!("{cpu:.2}% of one core"))
                .into(),
            disk: disk
                .map_or_else(
                    || "--".to_owned(),
                    |fs| format!("{} of {}", size(fs.used_bytes), size(fs.total_bytes)),
                )
                .into(),
        }
    }

    pub fn tiles(&self) -> [StatTile; 3] {
        [self.memory(), self.cpu(), self.host()]
    }

    pub fn disk(&self, busy: bool) -> DiskSummary {
        disk_summary(self.disk.report(), busy)
    }
}

fn warning_text(warning: &DiskWarning) -> String {
    match warning {
        DiskWarning::LowHostSpace { free_bytes, .. } => format!(
            "Only {} free on the drive that holds the engine disk.",
            size(*free_bytes),
        ),
        DiskWarning::NotSparse => {
            "The engine disk is not sparse, so space freed inside stays taken on Windows. \
             Reclaim fixes that."
                .to_owned()
        }
        DiskWarning::Slack { bytes } => format!(
            "The engine disk takes {} more on Windows than it holds. Reclaim returns it.",
            size(*bytes),
        ),
    }
}

/// `C:` for a drive root such as `C:\`, so the free space names its drive.
fn drive_letter(path: &std::path::Path) -> Option<String> {
    let text = path.to_str()?;
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => {
            Some(format!("{}:", letter.to_ascii_uppercase()))
        }
        _ => None,
    }
}

pub fn disk_summary(report: Option<&DiskReport>, busy: bool) -> DiskSummary {
    let Some(report) = report else {
        return DiskSummary {
            known: false,
            busy,
            ..DiskSummary::default()
        };
    };
    let (value, fraction) = match (&report.filesystem, &report.vhdx) {
        (Some(fs), _) => (
            format!("{} of {}", size(fs.used_bytes), size(fs.total_bytes)),
            fs.used_bytes as f32 / fs.total_bytes.max(1) as f32,
        ),
        (None, Some(_)) => ("known while the engine runs".to_owned(), 0.0),
        (None, None) => ("not installed".to_owned(), 0.0),
    };
    let free_label = match report
        .host
        .as_ref()
        .and_then(|host| drive_letter(&host.path))
    {
        Some(drive) => format!("Free on drive {drive}"),
        None => "Free on the drive".to_owned(),
    };
    DiskSummary {
        known: true,
        value: value.into(),
        fraction,
        file: report
            .vhdx
            .as_ref()
            .map(|vhdx| size(vhdx.allocated_bytes))
            .unwrap_or_default()
            .into(),
        free_label: free_label.into(),
        free: report
            .host
            .as_ref()
            .map(|host| size(host.free_bytes))
            .unwrap_or_default()
            .into(),
        warning: report
            .warnings
            .first()
            .map(warning_text)
            .unwrap_or_default()
            .into(),
        busy,
    }
}

/// The memory, CPU and host tiles as a model, so the history lives next to what it draws.
#[derive(Default)]
pub struct MetricsModel {
    history: RefCell<MetricsHistory>,
    notify: ModelNotify,
}

impl MetricsModel {
    pub fn update<R>(&self, change: impl FnOnce(&mut MetricsHistory) -> R) -> R {
        let result = change(&mut self.history.borrow_mut());
        for row in 0..3 {
            self.notify.row_changed(row);
        }
        result
    }

    pub fn read<R>(&self, read: impl FnOnce(&MetricsHistory) -> R) -> R {
        read(&self.history.borrow())
    }
}

impl Model for MetricsModel {
    type Data = StatTile;

    fn row_count(&self) -> usize {
        3
    }

    fn row_data(&self, row: usize) -> Option<StatTile> {
        let history = self.history.borrow();
        match row {
            0 => Some(history.memory()),
            1 => Some(history.cpu()),
            2 => Some(history.host()),
            _ => None,
        }
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use wisp_core::{
        disk::{FilesystemUsage, HostDrive, VhdxUsage},
        metrics::{EngineUsage, HostUsage, MemoryUsage, ProcessUsage, VmUsage},
    };

    use super::*;

    const MIB: u64 = 1 << 20;

    fn sample(at: u64, used_mib: u64, cpu: Option<f64>) -> MetricsSample {
        MetricsSample {
            at,
            host: HostUsage {
                wispd: Some(ProcessUsage {
                    working_set: 18 * MIB,
                    cpu_percent: Some(0.1),
                }),
                vmmem: Some(ProcessUsage {
                    working_set: 1200 * MIB,
                    cpu_percent: Some(4.2),
                }),
            },
            vm: Some(VmUsage {
                mem_total: 16 << 30,
                mem_available: 12 << 30,
                cpus: 16,
                load: [0.3, 0.2, 0.1],
            }),
            engine: Some(EngineUsage {
                memory: MemoryUsage {
                    used: used_mib * MIB,
                    current: used_mib * MIB + 100 * MIB,
                    max: Some(4 << 30),
                    anon: used_mib * MIB,
                    file: 100 * MIB,
                },
                cpu_percent: cpu,
                ..EngineUsage::default()
            }),
            ..MetricsSample::default()
        }
    }

    #[test]
    fn tiles_match_wisp_status() {
        let mut history = MetricsHistory::default();
        history.push(sample(1_000, 209, None));
        history.push(sample(3_000, 512, Some(2.71)));
        let [memory, cpu, host] = history.tiles();
        assert_eq!(memory.title, "Engine memory · 4GiB limit");
        assert_eq!(memory.value, "612MiB");
        assert_eq!(
            memory.detail,
            "512MiB anon · 100MiB file\n512MiB excl. inactive cache",
        );
        assert_eq!(cpu.title, "Engine CPU");
        assert_eq!(cpu.value, "2.71%");
        assert_eq!(cpu.detail, "100% = 1 of 16 cores\nIncludes engine services",);
        assert_eq!(host.value, "1.2GiB");
        assert_eq!(
            host.detail,
            "16GiB shared by all distros\nwispd uses 18MiB separately",
        );
        assert_eq!(cpu.line, "M149 45.8");
        assert!(memory.line.starts_with("M148 "), "{}", memory.line);
    }

    #[test]
    fn keeps_five_minutes_and_drops_repeats() {
        let mut history = MetricsHistory::default();
        history.replace(
            (1..=200)
                .map(|i| sample(i * 2_000, 100, Some(1.0)))
                .collect(),
        );
        assert_eq!(history.len(), POINTS);
        assert!(history.push(sample(400_000, 100, Some(1.0))));
        assert!(!history.push(sample(400_000, 100, None)), "already there");
        assert!(history.push(sample(402_000, 100, None)));
        assert_eq!(history.len(), POINTS);
        assert!(history.memory().line.starts_with("M0 "));
    }

    #[test]
    fn idle_engine_memory_retains_active_file_pages_in_the_working_set() {
        let mut history = MetricsHistory::default();
        let mut idle = sample(1, 300, Some(0.5));
        idle.engine.as_mut().unwrap().memory =
            MemoryUsage::new(400 * MIB, 100 * MIB, None, 130 * MIB, 250 * MIB);
        assert!(idle.containers.is_empty());
        history.push(idle);
        let memory = history.memory();
        assert_eq!(memory.value, "400MiB");
        assert_eq!(
            memory.detail,
            "130MiB anon · 250MiB file\n300MiB excl. inactive cache",
        );
        let footer = history.footer();
        assert_eq!(footer.memory, "400MiB incl. cache");
        assert_eq!(footer.cpu, "0.50% of one core");
    }

    #[test]
    fn missing_metrics_do_not_indicate_a_stopped_engine() {
        let mut history = MetricsHistory::default();
        history.push(MetricsSample {
            at: 1,
            engine: None,
            vm: None,
            ..sample(1, 0, None)
        });
        let [memory, cpu, _] = history.tiles();
        assert_eq!(memory.value, "--");
        assert_eq!(memory.detail, "Engine metrics unavailable");
        assert_eq!(cpu.value, "--");
        assert_eq!(memory.line, "");
        assert!(!history.footer().known);
    }

    #[test]
    fn history_only_seeds_the_charts_until_a_live_event_arrives() {
        let mut history = MetricsHistory::default();
        let event = sample(1, 300, Some(1.0));
        history.replace(vec![event.clone()]);
        assert!(!history.footer().known);
        assert_eq!(history.memory().value, "--");
        assert!(!history.memory().line.is_empty());
        history.push(event);
        assert!(
            history.footer().known,
            "a live event can overlap the history",
        );
        assert_eq!(history.len(), 1);
        assert_eq!(history.memory().value, "400MiB");
    }

    #[test]
    fn disk_comes_from_the_last_sample_that_had_it() {
        let mut report = DiskReport {
            vhdx: Some(VhdxUsage {
                path: PathBuf::from("ext4.vhdx"),
                logical_bytes: 20 << 30,
                allocated_bytes: 6 << 30,
                sparse: false,
            }),
            host: Some(HostDrive {
                path: PathBuf::from("C:\\"),
                free_bytes: 50 << 30,
                total_bytes: 500 << 30,
            }),
            filesystem: Some(FilesystemUsage {
                total_bytes: 1 << 40,
                used_bytes: 3 << 30,
                available_bytes: (1 << 40) - (3 << 30),
            }),
            ..DiskReport::default()
        };
        report.assess();
        let mut history = MetricsHistory::default();
        assert!(!history.disk(false).known);
        history.push(MetricsSample {
            disk: Some(report),
            ..sample(1, 100, None)
        });
        history.push(sample(2, 100, Some(0.0)));
        let disk = history.disk(true);
        assert!(disk.known && disk.busy);
        assert_eq!(disk.value, "3GiB of 1TiB");
        assert_eq!(disk.file, "6GiB");
        assert_eq!(disk.free_label, "Free on drive C:");
        assert_eq!(disk.free, "50GiB");
        assert!(
            disk.warning.starts_with("The engine disk is not sparse"),
            "{}",
            disk.warning,
        );
        assert!((disk.fraction - 3.0 / 1024.0).abs() < 1e-6);
        history.push(sample(33_000, 100, Some(0.0)));
        assert!(
            !history.disk(false).known,
            "a missed refresh expires the disk",
        );
        assert_eq!(history.footer().disk, "--");
    }

    #[test]
    fn the_free_space_names_its_drive() {
        assert_eq!(drive_letter(&PathBuf::from("d:\\")).as_deref(), Some("D:"));
        assert_eq!(drive_letter(&PathBuf::from("\\\\server\\share")), None);
        let stopped = DiskReport {
            vhdx: Some(VhdxUsage {
                path: PathBuf::from("ext4.vhdx"),
                logical_bytes: 20 << 30,
                allocated_bytes: 6 << 30,
                sparse: true,
            }),
            host: Some(HostDrive {
                path: PathBuf::from("\\\\server\\share"),
                free_bytes: 1 << 30,
                total_bytes: 2 << 30,
            }),
            ..DiskReport::default()
        };
        let disk = disk_summary(Some(&stopped), false);
        assert_eq!(disk.value, "known while the engine runs");
        assert_eq!(disk.file, "6GiB");
        assert_eq!(disk.free_label, "Free on the drive");
    }
}
