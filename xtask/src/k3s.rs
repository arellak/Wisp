//! Compare measurements collected on an isolated guest without starting a cluster.
use std::path::PathBuf;

use anyhow::{Context, ensure};
use serde::Deserialize;

#[derive(clap::Args)]
pub struct Args {
    /// JSON file containing three matched trials on the same host
    input: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Experiment {
    isolated_network: bool,
    sibling_network_unchanged: bool,
    trials: [Trial; 3],
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    docker: Metrics,
    cri_dockerd: Cluster,
    containerd: Cluster,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cluster {
    windows_node_ready: bool,
    after_disable_memory_bytes: u64,
    metrics: Metrics,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Metrics {
    startup_ms: u64,
    idle_memory_bytes: u64,
    idle_cpu_usec_300s: u64,
    disk_bytes: u64,
    workload_memory_bytes: u64,
}

fn paired(trials: &[Trial; 3], metric: impl Fn(&Trial) -> (u64, u64)) -> i128 {
    let mut values = trials.each_ref().map(|trial| {
        let (actual, baseline) = metric(trial);
        i128::from(actual) - i128::from(baseline)
    });
    values.sort_unstable();
    values[1]
}

fn report(data: &Experiment) -> anyhow::Result<String> {
    ensure!(
        data.isolated_network && data.sibling_network_unchanged,
        "Missing isolation or unchanged sibling network evidence.",
    );
    for (i, trial) in data.trials.iter().enumerate() {
        for cluster in [&trial.cri_dockerd, &trial.containerd] {
            ensure!(
                cluster.windows_node_ready,
                "Trial {} has no ready Windows kubectl result.",
                i + 1,
            );
        }
        for m in [
            &trial.docker,
            &trial.cri_dockerd.metrics,
            &trial.containerd.metrics,
        ] {
            ensure!(
                m.startup_ms > 0
                    && m.idle_memory_bytes > 0
                    && m.disk_bytes > 0
                    && m.workload_memory_bytes > 0,
                "Incomplete measurements in trial {}.",
                i + 1,
            );
        }
    }
    let mut text = String::from("Median paired change from Docker alone over three trials\n");
    for (label, docker) in [("cri-dockerd", true), ("containerd", false)] {
        let cluster: fn(&Trial) -> &Cluster = if docker {
            |t| &t.cri_dockerd
        } else {
            |t| &t.containerd
        };
        let delta = |metric: fn(&Metrics) -> u64| {
            paired(&data.trials, |t| {
                (metric(&cluster(t).metrics), metric(&t.docker))
            })
        };
        let mib = |bytes: i128| bytes as f64 / 1_048_576.0;
        let residual = paired(&data.trials, |t| {
            (
                cluster(t).after_disable_memory_bytes,
                t.docker.idle_memory_bytes,
            )
        });
        text.push_str(&format!(
            "{label}  startup {:+} ms  idle {:+.2} MiB  CPU {:+.3}% of one core  disk {:+.2} MiB  workload {:+.2} MiB  after disable {:+.2} MiB\n",
            delta(|m| m.startup_ms),
            mib(delta(|m| m.idle_memory_bytes)),
            delta(|m| m.idle_cpu_usec_300s) as f64 / 3_000_000.0,
            mib(delta(|m| m.disk_bytes)),
            mib(delta(|m| m.workload_memory_bytes)),
            mib(residual),
        ));
    }
    Ok(text)
}

pub fn run(args: Args) -> anyhow::Result<()> {
    let file = std::fs::File::open(&args.input).context("open K3s trial file")?;
    let data = serde_json::from_reader(file).context("read K3s trial JSON")?;
    print!("{}", report(&data)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn example() -> serde_json::Value {
        let metrics = |start| {
            json!({"startup_ms":start, "idle_memory_bytes":1048576,
            "idle_cpu_usec_300s":3, "disk_bytes":4, "workload_memory_bytes":7})
        };
        let cluster = |start| {
            json!({"windows_node_ready":true,"after_disable_memory_bytes":0,
            "metrics":metrics(start)})
        };
        let trial = |base, actual| {
            json!({"docker":metrics(base), "cri_dockerd":cluster(actual),
            "containerd":cluster(base)})
        };
        json!({"isolated_network":true, "sibling_network_unchanged":true,
            "trials":[trial(1,101),trial(100,105),trial(500,1)]})
    }

    #[test]
    fn takes_median_of_paired_changes_and_keeps_negative_deltas() {
        let text = report(&serde_json::from_value(example()).unwrap()).unwrap();
        assert!(text.contains("cri-dockerd  startup +5 ms"));
        assert!(text.contains("containerd  startup +0 ms"));
        assert!(text.contains("after disable -1.00 MiB"));
    }

    #[test]
    fn rejects_incomplete_trials_and_missing_isolation_or_readiness() {
        for key in ["isolated_network", "sibling_network_unchanged"] {
            let mut input = example();
            input[key] = json!(false);
            assert!(report(&serde_json::from_value(input).unwrap()).is_err());
        }
        let mut input = example();
        input["trials"][1]["containerd"]["windows_node_ready"] = json!(false);
        assert!(report(&serde_json::from_value(input.clone()).unwrap()).is_err());
        input["trials"].as_array_mut().unwrap().pop();
        assert!(serde_json::from_value::<Experiment>(input).is_err());
    }
}
