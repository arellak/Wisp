//! The helper that replaces the install: a copy of wispd outside the install directory, so
//! msiexec can replace `wispd.exe`, started as `wisp-updater.exe --apply-update <plan>`.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use tracing::{info, warn};
use wisp_update::{
    InstallPlan,
    install::{MsiCommand, Runner},
};

use super::UpdateDirs;

pub const APPLY_FLAG: &str = "--apply-update";
const EXIT_POLL: Duration = Duration::from_millis(250);

/// Starts the helper for a plan; tests replace it so nothing is ever installed.
pub trait HelperLauncher: Send + Sync + 'static {
    fn launch(&self, plan: &InstallPlan, dirs: &UpdateDirs) -> io::Result<()>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ExeHelper;

impl HelperLauncher for ExeHelper {
    fn launch(&self, plan: &InstallPlan, dirs: &UpdateDirs) -> io::Result<()> {
        let plan_file = dirs.plan();
        plan.save(&plan_file).map_err(io::Error::other)?;
        let helper = dirs.helper();
        fs::copy(std::env::current_exe()?, &helper)?;
        info!(helper = %helper.display(), plan = %plan_file.display(), "starting the update helper");
        wisp_ipc::spawn_detached(&helper, &[OsStr::new(APPLY_FLAG), plan_file.as_os_str()])
            .map(drop)
    }
}

/// `wispd --apply-update <plan>`: carries the plan out and starts the installed wispd again.
pub fn apply(plan_file: &Path) -> anyhow::Result<()> {
    let plan = InstallPlan::load(plan_file)?;
    info!(version = %plan.version, "applying an update");
    let result = plan.run(&SystemRunner);
    info!(outcome = %result.outcome, "the update helper is done");
    Ok(())
}

struct SystemRunner;

impl Runner for SystemRunner {
    fn wait_for_exit(&self, pid: u32, timeout: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            match wisp_platform::probe::processes() {
                Ok(list) if list.iter().all(|process| process.pid != pid) => return true,
                Ok(_) => {}
                Err(e) => {
                    warn!(error = %e, "cannot list processes");
                    return false;
                }
            }
            std::thread::sleep(EXIT_POLL);
        }
        false
    }

    fn msiexec(&self, command: &MsiCommand) -> io::Result<i32> {
        let mut process = Command::new(msiexec());
        process.args(&command.args);
        for property in &command.properties {
            raw_arg(&mut process, property);
        }
        Ok(process.status()?.code().unwrap_or(-1))
    }

    fn start(&self, program: &Path) -> io::Result<()> {
        wisp_ipc::spawn_detached(program, &[]).map(drop)
    }
}

/// msiexec from System32, not whatever `msiexec.exe` the PATH finds first.
fn msiexec() -> PathBuf {
    std::env::var_os("SystemRoot")
        .filter(|root| !root.is_empty())
        .map_or_else(
            || PathBuf::from("msiexec.exe"),
            |root| PathBuf::from(root).join("System32").join("msiexec.exe"),
        )
}

/// msiexec reads `NAME=""` itself; the standard quoting would turn it into `"NAME=\"\""`.
#[cfg(windows)]
fn raw_arg(command: &mut Command, arg: &str) {
    use std::os::windows::process::CommandExt;
    command.raw_arg(arg);
}

#[cfg(not(windows))]
fn raw_arg(command: &mut Command, arg: &str) {
    command.arg(arg);
}
