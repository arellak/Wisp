use std::fmt::Write as _;

use serde::Serialize;

use super::stats::{Window, across_runs, median_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    Idle,
    EngineRunning,
    Compose,
    Build,
    BuildIdle,
    WarmStart,
    Gui,
    GuiClosed,
    Cli,
}

impl Scenario {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "1 idle",
            Self::EngineRunning => "2 engine running, 0 containers",
            Self::Compose => "3 compose stack",
            Self::Build => "4a large build",
            Self::BuildIdle => "4b idle after the build",
            Self::WarmStart => "5 warm start to docker ps",
            Self::Gui => "6 GUI open on the dashboard",
            Self::GuiClosed => "6b GUI closed",
            Self::Cli => "wisp CLI (status --json)",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Extras {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warm_start_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_shutdown_seconds: Option<f64>,
    /// The scenario's median `vmmemWSL` private working set minus the idle run's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm_delta_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub containers_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_private_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_peak_working_set_mib: Option<f64>,
    /// The first seconds after the build, to compare with the end of the idle period.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm_after_build_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distro_after_build_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distro_running: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScenarioRun {
    pub scenario: Scenario,
    pub run: usize,
    pub window: Window,
    pub extras: Extras,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub scenario: Scenario,
    pub runs: usize,
    pub window: Window,
    pub extras: Extras,
}

fn median_extras(extras: &[&Extras]) -> Extras {
    let pick = |f: &dyn Fn(&Extras) -> Option<f64>| {
        median_of(&extras.iter().map(|e| f(e)).collect::<Vec<_>>())
    };
    Extras {
        seconds: pick(&|e| e.seconds),
        warm_start_ms: pick(&|e| e.warm_start_ms),
        idle_shutdown_seconds: pick(&|e| e.idle_shutdown_seconds),
        vm_delta_mib: pick(&|e| e.vm_delta_mib),
        containers_mib: pick(&|e| e.containers_mib),
        cli_private_mib: pick(&|e| e.cli_private_mib),
        cli_peak_working_set_mib: pick(&|e| e.cli_peak_working_set_mib),
        vm_after_build_mib: pick(&|e| e.vm_after_build_mib),
        distro_after_build_mib: pick(&|e| e.distro_after_build_mib),
        distro_running: extras
            .iter()
            .filter_map(|e| e.distro_running)
            .reduce(|a, b| a || b),
    }
}

pub fn summarize(runs: &[ScenarioRun]) -> Vec<Summary> {
    let mut scenarios: Vec<Scenario> = runs.iter().map(|r| r.scenario).collect();
    scenarios.sort();
    scenarios.dedup();
    scenarios
        .into_iter()
        .map(|scenario| {
            let of: Vec<&ScenarioRun> = runs.iter().filter(|r| r.scenario == scenario).collect();
            let windows: Vec<&Window> = of.iter().map(|r| &r.window).collect();
            let extras: Vec<&Extras> = of.iter().map(|r| &r.extras).collect();
            Summary {
                scenario,
                runs: of.len(),
                window: across_runs(&windows),
                extras: median_extras(&extras),
            }
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Machine {
    pub cpu: String,
    pub logical_processors: usize,
    pub memory_gib: f64,
    pub os: String,
    pub wsl: String,
    pub docker_desktop: Option<String>,
    pub engine: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Load {
    pub waited_seconds: u64,
    /// Build processes still running when the measurement started anyway.
    pub still_running: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Durations {
    pub idle: u64,
    pub engine: u64,
    pub compose: u64,
    pub build_idle: u64,
    pub gui: u64,
    pub tail: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub target: String,
    pub started_unix: u64,
    pub machine: Machine,
    pub load: Load,
    pub durations: Durations,
    pub first_start_seconds: Option<f64>,
    pub summary: Vec<Summary>,
    pub runs: Vec<ScenarioRun>,
    pub notes: Vec<String>,
    pub unreadable_processes: Vec<String>,
}

fn cell(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| format!("{v:.1}"))
}

fn cpu(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| format!("{v:.2}"))
}

fn level(median: Option<f64>, max: Option<f64>) -> String {
    match (median, max) {
        (None, None) => "-".to_owned(),
        _ => format!("{} / {}", cell(median), cell(max)),
    }
}

fn other(summary: &Summary) -> String {
    let e = &summary.extras;
    let mut parts = Vec::new();
    if let Some(ms) = e.warm_start_ms {
        parts.push(format!("docker ps {ms:.0} ms"));
    }
    if let Some(s) = e.seconds {
        parts.push(format!("{s:.1} s"));
    }
    if let Some(s) = e.idle_shutdown_seconds {
        parts.push(format!("idle shutdown after {s:.0} s"));
    }
    if let Some(m) = e.containers_mib {
        parts.push(format!("containers {m:.1} MiB"));
    }
    if let Some(m) = e.cli_private_mib {
        parts.push(format!("CLI private {m:.1} MiB"));
    }
    if let Some(m) = e.cli_peak_working_set_mib {
        parts.push(format!("CLI peak WS {m:.1} MiB"));
    }
    if let Some(m) = e.vm_after_build_mib {
        parts.push(format!("VM right after build {m:.0} MiB"));
    }
    if let Some(m) = e.distro_after_build_mib {
        parts.push(format!("distro right after build {m:.0} MiB"));
    }
    if e.distro_running == Some(false) {
        parts.push("distro stopped".to_owned());
    }
    for (name, mib) in &summary.window.by_process_mib {
        parts.push(format!("{name} {mib:.1}"));
    }
    parts.join("; ")
}

/// Medians over runs; `a / b` is the median / the peak.
pub fn markdown(summary: &[Summary]) -> String {
    let mut out = String::from(
        "| Scenario | Runs | Host processes MiB | Host CPU % | vmmemWSL MiB | VM Δ vs idle MiB | VM CPU % | Distro cgroup MiB | Engine cgroup MiB | Engine CPU % | VHDX MiB | Other |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for s in summary {
        let w = &s.window;
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            s.scenario.label(),
            s.runs,
            level(w.product_private_mib.median, w.product_private_mib.max),
            cpu(w.product_cpu_percent),
            level(w.vm_private_mib.median, w.vm_private_mib.max),
            cell(s.extras.vm_delta_mib),
            cpu(w.vm_cpu_percent),
            level(w.distro_mib.median, w.distro_mib.max),
            level(w.engine_mib.median, w.engine_mib.max),
            cpu(w.engine_cpu_percent),
            cell(w.vhdx_allocated_mib),
            other(s),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::stats::Level;

    fn run(scenario: Scenario, run: usize, mib: f64, warm: Option<f64>) -> ScenarioRun {
        ScenarioRun {
            scenario,
            run,
            window: Window {
                product_private_mib: Level {
                    median: Some(mib),
                    max: Some(mib + 1.0),
                },
                ..Window::default()
            },
            extras: Extras {
                warm_start_ms: warm,
                distro_running: Some(false),
                ..Extras::default()
            },
        }
    }

    #[test]
    fn summaries_take_the_median_run_per_scenario() {
        let runs = [
            run(Scenario::WarmStart, 1, 9.0, Some(1500.0)),
            run(Scenario::Idle, 1, 8.0, None),
            run(Scenario::Idle, 2, 12.0, None),
            run(Scenario::Idle, 3, 10.0, None),
            run(Scenario::WarmStart, 2, 9.0, Some(900.0)),
            run(Scenario::WarmStart, 3, 9.0, Some(1100.0)),
        ];
        let summary = summarize(&runs);
        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].scenario, Scenario::Idle);
        assert_eq!(summary[0].runs, 3);
        assert_eq!(summary[0].window.product_private_mib.median, Some(10.0));
        assert_eq!(summary[1].extras.warm_start_ms, Some(1100.0));
        assert_eq!(summary[1].extras.distro_running, Some(false));
    }

    #[test]
    fn the_table_has_one_row_per_scenario() {
        let summary = summarize(&[
            run(Scenario::Idle, 1, 8.24, None),
            run(Scenario::WarmStart, 1, 9.0, Some(1234.0)),
        ]);
        let table = markdown(&summary);
        assert_eq!(table.lines().count(), 4);
        assert!(table.contains("| 1 idle | 1 | 8.2 / 9.2 | - |"), "{table}");
        assert!(
            table.contains("docker ps 1234 ms; distro stopped"),
            "{table}",
        );
    }
}
