use serde::Serialize;

use super::sampler::Sample;

pub fn median(values: &[f64]) -> Option<f64> {
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    Some(if sorted.len().is_multiple_of(2) {
        f64::midpoint(sorted[middle - 1], sorted[middle])
    } else {
        sorted[middle]
    })
}

pub fn mean(values: &[f64]) -> Option<f64> {
    let finite: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if finite.is_empty() {
        return None;
    }
    Some(finite.iter().sum::<f64>() / finite.len() as f64)
}

pub fn max(values: &[f64]) -> Option<f64> {
    values
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .max_by(f64::total_cmp)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Level {
    pub median: Option<f64>,
    pub max: Option<f64>,
}

impl Level {
    pub fn of(values: &[f64]) -> Self {
        Self {
            median: median(values),
            max: max(values),
        }
    }
}

/// One measured window: memory in MiB, CPU in percent of all logical processors.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Window {
    pub seconds: f64,
    pub samples: usize,
    pub product_private_mib: Level,
    pub product_cpu_percent: Option<f64>,
    pub by_process_mib: Vec<(String, f64)>,
    pub vm_private_mib: Level,
    pub vm_working_set_mib: Level,
    pub vm_cpu_percent: Option<f64>,
    pub distro_mib: Level,
    pub engine_mib: Level,
    pub engine_cpu_percent: Option<f64>,
    pub vhdx_allocated_mib: Option<f64>,
}

const MIB: f64 = 1024.0 * 1024.0;

fn mib(bytes: u64) -> f64 {
    bytes as f64 / MIB
}

fn column(samples: &[Sample], pick: impl Fn(&Sample) -> Option<f64>) -> Vec<f64> {
    samples.iter().filter_map(pick).collect()
}

impl Window {
    pub fn of(samples: &[Sample]) -> Self {
        let seconds = match (samples.first(), samples.last()) {
            (Some(first), Some(last)) => last.at - first.at,
            _ => 0.0,
        };
        let mut names: Vec<String> = samples
            .iter()
            .flat_map(|s| s.by_process.keys().cloned())
            .collect();
        names.sort();
        names.dedup();
        let by_process_mib = names
            .into_iter()
            .filter_map(|name| {
                let values: Vec<f64> = samples
                    .iter()
                    .map(|s| s.by_process.get(&name).copied().map_or(0.0, mib))
                    .collect();
                median(&values).map(|m| (name, m))
            })
            .collect();
        Self {
            seconds,
            samples: samples.len(),
            product_private_mib: Level::of(&column(samples, |s| Some(mib(s.product_private)))),
            product_cpu_percent: mean(&column(samples, |s| s.product_cpu)),
            by_process_mib,
            vm_private_mib: Level::of(&column(samples, |s| s.vm_private.map(mib))),
            vm_working_set_mib: Level::of(&column(samples, |s| s.vm_working_set.map(mib))),
            vm_cpu_percent: mean(&column(samples, |s| s.vm_cpu)),
            distro_mib: Level::of(&column(samples, |s| s.distro_memory.map(mib))),
            engine_mib: Level::of(&column(samples, |s| s.engine_memory.map(mib))),
            engine_cpu_percent: mean(&column(samples, |s| s.engine_cpu)),
            vhdx_allocated_mib: samples.iter().rev().find_map(|s| s.vhdx_allocated.map(mib)),
        }
    }
}

/// The median over runs of each run's statistic.
pub fn across_runs(windows: &[&Window]) -> Window {
    let pick = |f: &dyn Fn(&Window) -> Option<f64>| -> Option<f64> {
        median(&windows.iter().filter_map(|w| f(w)).collect::<Vec<_>>())
    };
    let level = |f: &dyn Fn(&Window) -> Level| Level {
        median: pick(&|w| f(w).median),
        max: pick(&|w| f(w).max),
    };
    let mut names: Vec<String> = windows
        .iter()
        .flat_map(|w| w.by_process_mib.iter().map(|(n, _)| n.clone()))
        .collect();
    names.sort();
    names.dedup();
    let by_process_mib = names
        .into_iter()
        .filter_map(|name| {
            let value = pick(&|w| {
                w.by_process_mib
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| *v)
            })?;
            Some((name, value))
        })
        .collect();
    Window {
        seconds: pick(&|w| Some(w.seconds)).unwrap_or_default(),
        samples: windows.iter().map(|w| w.samples).sum(),
        product_private_mib: level(&|w| w.product_private_mib),
        product_cpu_percent: pick(&|w| w.product_cpu_percent),
        by_process_mib,
        vm_private_mib: level(&|w| w.vm_private_mib),
        vm_working_set_mib: level(&|w| w.vm_working_set_mib),
        vm_cpu_percent: pick(&|w| w.vm_cpu_percent),
        distro_mib: level(&|w| w.distro_mib),
        engine_mib: level(&|w| w.engine_mib),
        engine_cpu_percent: pick(&|w| w.engine_cpu_percent),
        vhdx_allocated_mib: pick(&|w| w.vhdx_allocated_mib),
    }
}

pub fn median_of(values: &[Option<f64>]) -> Option<f64> {
    median(&values.iter().flatten().copied().collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn sample(at: f64, product: u64, vm: Option<u64>, cpu: Option<f64>) -> Sample {
        Sample {
            at,
            product_private: product,
            by_process: BTreeMap::from([("wispd.exe".to_owned(), product)]),
            product_cpu: cpu,
            vm_private: vm,
            vm_working_set: vm,
            ..Sample::default()
        }
    }

    #[test]
    fn median_of_odd_and_even_counts() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some(2.5));
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[f64::NAN, 5.0]), Some(5.0));
    }

    #[test]
    fn mean_and_max_skip_non_finite_values() {
        assert_eq!(mean(&[1.0, 2.0, f64::INFINITY]), Some(1.5));
        assert_eq!(max(&[1.0, 7.0, 3.0]), Some(7.0));
        assert_eq!(max(&[]), None);
    }

    #[test]
    fn a_window_converts_to_mib_and_averages_cpu() {
        let samples = [
            sample(0.0, 10 << 20, Some(100 << 20), None),
            sample(1.0, 12 << 20, Some(300 << 20), Some(0.5)),
            sample(2.0, 14 << 20, None, Some(1.5)),
        ];
        let window = Window::of(&samples);
        assert_eq!(window.seconds, 2.0);
        assert_eq!(window.samples, 3);
        assert_eq!(window.product_private_mib.median, Some(12.0));
        assert_eq!(window.product_private_mib.max, Some(14.0));
        assert_eq!(window.product_cpu_percent, Some(1.0));
        assert_eq!(window.vm_private_mib.median, Some(200.0));
        assert_eq!(window.engine_mib.median, None);
        assert_eq!(window.by_process_mib, vec![("wispd.exe".to_owned(), 12.0)]);
    }

    #[test]
    fn a_process_missing_from_some_samples_counts_as_zero_there() {
        let mut gui = sample(1.0, 50 << 20, None, None);
        gui.by_process.insert("wisp-gui.exe".to_owned(), 40 << 20);
        let samples = [sample(0.0, 10 << 20, None, None), gui.clone(), gui];
        let window = Window::of(&samples);
        let gui = window
            .by_process_mib
            .iter()
            .find(|(n, _)| n == "wisp-gui.exe")
            .map(|(_, v)| *v);
        assert_eq!(gui, Some(40.0));
    }

    #[test]
    fn runs_combine_by_median() {
        let windows: Vec<Window> = [10.0, 30.0, 20.0]
            .into_iter()
            .map(|v| Window {
                product_private_mib: Level {
                    median: Some(v),
                    max: Some(v * 2.0),
                },
                product_cpu_percent: Some(v / 10.0),
                by_process_mib: vec![("wispd.exe".to_owned(), v)],
                ..Window::default()
            })
            .collect();
        let refs: Vec<&Window> = windows.iter().collect();
        let combined = across_runs(&refs);
        assert_eq!(combined.product_private_mib.median, Some(20.0));
        assert_eq!(combined.product_private_mib.max, Some(40.0));
        assert_eq!(combined.product_cpu_percent, Some(2.0));
        assert_eq!(
            combined.by_process_mib,
            vec![("wispd.exe".to_owned(), 20.0)],
        );
        assert_eq!(combined.engine_mib.median, None);
    }

    #[test]
    fn median_of_ignores_missing_runs() {
        assert_eq!(median_of(&[Some(1.0), None, Some(3.0)]), Some(2.0));
        assert_eq!(median_of(&[None]), None);
    }
}
