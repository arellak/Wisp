use std::time::Instant;

use anyhow::bail;

use crate::util::{cargo, cargo_subcommand_available, run_status, set_jobs, workspace_root};

/// wisp-agent's Linux-only code is only compiled for this target.
const AGENT_TARGET: &str = "x86_64-unknown-linux-musl";

#[derive(clap::Args)]
pub struct CheckArgs {
    /// Only run fmt and clippy
    #[arg(long)]
    fast: bool,
    /// Also run the WSL integration suite (#32)
    #[arg(long)]
    integration: bool,
    /// Limit cargo build parallelism (sets CARGO_BUILD_JOBS)
    #[arg(short, long)]
    jobs: Option<u16>,
}

enum Outcome {
    Passed,
    Failed,
    Skipped(&'static str),
}

struct Step {
    name: &'static str,
    outcome: Outcome,
    seconds: f32,
}

pub fn run(args: CheckArgs) -> anyhow::Result<()> {
    if let Some(jobs) = args.jobs {
        set_jobs(jobs);
    }
    let mut steps = Vec::new();
    let mut record = |name: &'static str, f: &dyn Fn() -> anyhow::Result<Outcome>| {
        println!("==> {name}");
        let start = Instant::now();
        let outcome = f()?;
        steps.push(Step {
            name,
            outcome,
            seconds: start.elapsed().as_secs_f32(),
        });
        anyhow::Ok(())
    };

    record("fmt", &|| {
        let mut c = cargo();
        c.args(["fmt", "--all", "--check"]);
        passed(run_status(c)?)
    })?;
    record("clippy", &|| {
        let mut c = cargo();
        c.args([
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]);
        passed(run_status(c)?)
    })?;
    record("clippy-agent", &|| {
        let mut c = cargo();
        c.args([
            "clippy",
            "--package",
            "wisp-agent",
            "--package",
            "wisp-agent-proto",
            "--target",
            AGENT_TARGET,
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]);
        passed(run_status(c)?)
    })?;
    if !args.fast {
        record("test", &|| {
            let mut c = cargo();
            c.args(["test", "--workspace", "--all-targets"]);
            passed(run_status(c)?)
        })?;
        record("deny", &|| {
            if !cargo_subcommand_available("deny") {
                return Ok(Outcome::Skipped(
                    "cargo-deny is not installed: cargo install --locked cargo-deny",
                ));
            }
            let mut c = cargo();
            c.args(["deny", "--log-level", "error", "check"]);
            passed(run_status(c)?)
        })?;
    }
    if args.integration {
        record("integration", &|| {
            if !workspace_root().join("crates/wisp-integration").is_dir() {
                return Ok(Outcome::Skipped(
                    "the integration suite does not exist yet (#32)",
                ));
            }
            let mut c = cargo();
            c.args([
                "test",
                "-p",
                "wisp-integration",
                "--",
                "--ignored",
                "--test-threads=1",
            ]);
            c.env("WISP_INTEGRATION", "1");
            passed(run_status(c)?)
        })?;
    }

    println!();
    let mut failed = false;
    for step in &steps {
        let label = match &step.outcome {
            Outcome::Passed => "ok".to_owned(),
            Outcome::Failed => {
                failed = true;
                "FAILED".to_owned()
            }
            Outcome::Skipped(why) => format!("skipped ({why})"),
        };
        println!("{:<12} {:>6.1}s  {label}", step.name, step.seconds);
    }
    if failed {
        bail!("checks failed");
    }
    Ok(())
}

fn passed(ok: bool) -> anyhow::Result<Outcome> {
    Ok(if ok { Outcome::Passed } else { Outcome::Failed })
}
