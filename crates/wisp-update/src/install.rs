//! What replaces the install once the user agreed. wispd writes an [`InstallPlan`], starts a
//! copy of itself outside the install directory to carry it out, and exits; the copy waits for
//! wispd to go, runs msiexec per-user (no UAC) and starts the installed wispd again, the new one
//! or, when the install failed, the old one.

use std::{
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    UpdateError,
    manifest::Installer,
    record::{InstallResult, unix_now},
    releases::verify_file,
};

/// How long the helper waits for the old wispd to exit before it installs anyway; msiexec's
/// own `wisp shutdown` step then stops it.
pub const EXIT_WAIT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallPlan {
    /// The version the plan installs.
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for_pid: Option<u32>,
    pub steps: Vec<InstallStep>,
    /// Run when a step fails after the installed product was removed, so Wisp stays installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<InstallStep>,
    /// The installed wispd, started once msiexec is done.
    pub restart: PathBuf,
    pub log_dir: PathBuf,
    pub result: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum InstallStep {
    /// Installs the package, replacing an older one (the MSI's major upgrade).
    Install {
        msi: PathBuf,
        installer: Installer,
        #[serde(default)]
        properties: Vec<MsiProperty>,
    },
    /// Uninstalls the product of this package, keeping the engine data.
    Remove { msi: PathBuf },
}

/// A public MSI property such as `WISP_AUTOSTART=1`. Names and values are restricted so the
/// command line needs no quoting beyond an empty value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsiProperty {
    pub name: String,
    pub value: String,
}

impl MsiProperty {
    pub fn new(name: &str, value: &str) -> Self {
        Self {
            name: name.to_owned(),
            value: value.to_owned(),
        }
    }

    pub fn flag(name: &str, on: bool) -> Self {
        Self::new(name, if on { "1" } else { "" })
    }

    fn valid(&self) -> bool {
        !self.name.is_empty()
            && self
                .name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && self.value.bytes().all(|b| b.is_ascii_alphanumeric())
    }

    /// `NAME=value`, or `NAME=""` to clear it.
    pub fn to_arg(&self) -> String {
        if self.value.is_empty() {
            format!("{}=\"\"", self.name)
        } else {
            format!("{}={}", self.name, self.value)
        }
    }
}

/// One msiexec run: plain arguments, then properties the runner passes verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsiCommand {
    pub args: Vec<OsString>,
    pub properties: Vec<String>,
}

impl MsiCommand {
    fn new(step: &InstallStep, log: &Path) -> Self {
        let (action, msi, properties) = match step {
            InstallStep::Install {
                msi, properties, ..
            } => ("/i", msi, properties.as_slice()),
            InstallStep::Remove { msi } => ("/x", msi, &[][..]),
        };
        Self {
            args: vec![
                action.into(),
                msi.into(),
                "/passive".into(),
                "/norestart".into(),
                "/l*v".into(),
                log.into(),
            ],
            properties: properties.iter().map(MsiProperty::to_arg).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InstallOutcome {
    Succeeded,
    /// Installed; Windows wants a restart to replace a file that was in use.
    RebootRequired,
    Cancelled,
    Failed {
        exit_code: i32,
    },
    /// The package changed after its download and was not run.
    Rejected {
        message: String,
    },
    /// msiexec could not be started.
    NotStarted {
        message: String,
    },
}

impl InstallOutcome {
    pub fn from_exit_code(code: i32) -> Self {
        match code {
            0 => Self::Succeeded,
            1641 | 3010 => Self::RebootRequired,
            1602 => Self::Cancelled,
            code => Self::Failed { exit_code: code },
        }
    }

    pub fn installed(&self) -> bool {
        matches!(self, Self::Succeeded | Self::RebootRequired)
    }
}

impl fmt::Display for InstallOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Succeeded => f.write_str("installed"),
            Self::RebootRequired => f.write_str("installed; restart Windows to finish"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Failed { exit_code: 1618 } => {
                f.write_str("another installation was running (msiexec 1618)")
            }
            Self::Failed { exit_code } => write!(f, "msiexec failed with exit code {exit_code}"),
            Self::Rejected { message } => write!(f, "not run: {message}"),
            Self::NotStarted { message } => write!(f, "msiexec did not start: {message}"),
        }
    }
}

/// The side effects of carrying out a plan; tests replace them so nothing is ever installed.
pub trait Runner {
    /// `true` once the process is gone, `false` after `timeout`.
    fn wait_for_exit(&self, pid: u32, timeout: Duration) -> bool;

    fn msiexec(&self, command: &MsiCommand) -> io::Result<i32>;

    fn start(&self, program: &Path) -> io::Result<()>;
}

impl InstallPlan {
    pub fn load(path: &Path) -> Result<Self, UpdateError> {
        let bytes = fs::read(path).map_err(|e| UpdateError::io(path, e))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| UpdateError::io(path, io::Error::new(io::ErrorKind::InvalidData, e)))
    }

    pub fn save(&self, path: &Path) -> Result<(), UpdateError> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| UpdateError::io(path, io::Error::other(e)))?;
        crate::record::write_atomic(path, &bytes)
    }

    pub fn validate(&self) -> Result<(), UpdateError> {
        let all = self.steps.iter().chain(&self.fallback);
        for step in all {
            if let InstallStep::Install { properties, .. } = step
                && let Some(bad) = properties.iter().find(|p| !p.valid())
            {
                return Err(UpdateError::InvalidManifest(format!(
                    "the install plan has an invalid MSI property `{}`",
                    bad.name,
                )));
            }
        }
        Ok(())
    }

    /// Carries the plan out, records the result and starts wispd again.
    pub fn run(&self, runner: &dyn Runner) -> InstallResult {
        if let Some(pid) = self.wait_for_pid
            && !runner.wait_for_exit(pid, EXIT_WAIT)
        {
            warn!(pid, "wispd is still running; msiexec stops it");
        }
        let outcome = match self.validate() {
            Ok(()) => self.run_steps(runner),
            Err(e) => InstallOutcome::Rejected {
                message: e.to_string(),
            },
        };
        let result = InstallResult {
            version: self.version.clone(),
            outcome,
            log_dir: self.log_dir.clone(),
            finished_at: unix_now(),
        };
        if let Err(e) = result.save(&self.result) {
            warn!(error = %e, "cannot record the install result");
        }
        if let Err(e) = runner.start(&self.restart) {
            warn!(error = %e, program = %self.restart.display(), "cannot start wispd again");
        }
        result
    }

    /// The first failure ends the plan; otherwise a step that needs a restart of Windows makes
    /// the whole plan need one.
    fn run_steps(&self, runner: &dyn Runner) -> InstallOutcome {
        let mut removed = false;
        let mut reboot = false;
        for (index, step) in self.steps.iter().enumerate() {
            let outcome = self.run_step(runner, step, index);
            if !outcome.installed() {
                if removed && let Some(fallback) = &self.fallback {
                    warn!(%outcome, "the install failed after the removal; reinstalling");
                    let restored = self.run_step(runner, fallback, self.steps.len());
                    info!(outcome = %restored, "reinstalled the previous package");
                }
                return outcome;
            }
            reboot |= outcome == InstallOutcome::RebootRequired;
            removed |= matches!(step, InstallStep::Remove { .. });
        }
        if reboot {
            InstallOutcome::RebootRequired
        } else {
            InstallOutcome::Succeeded
        }
    }

    fn run_step(&self, runner: &dyn Runner, step: &InstallStep, index: usize) -> InstallOutcome {
        if let InstallStep::Install { msi, installer, .. } = step
            && let Err(e) = verify_file(msi, installer)
        {
            return InstallOutcome::Rejected {
                message: e.to_string(),
            };
        }
        let log = self
            .log_dir
            .join(format!("msiexec-{}-{index}.log", self.version));
        let command = MsiCommand::new(step, &log);
        info!(args = ?command.args, properties = ?command.properties, "running msiexec");
        match runner.msiexec(&command) {
            Ok(code) => InstallOutcome::from_exit_code(code),
            Err(e) => InstallOutcome::NotStarted {
                message: e.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque};

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::{hex, manifest::Arch};

    #[derive(Default)]
    struct FakeRunner {
        exits: RefCell<VecDeque<i32>>,
        commands: RefCell<Vec<MsiCommand>>,
        started: RefCell<Vec<PathBuf>>,
        waited: RefCell<Vec<u32>>,
    }

    impl Runner for FakeRunner {
        fn wait_for_exit(&self, pid: u32, _timeout: Duration) -> bool {
            self.waited.borrow_mut().push(pid);
            true
        }

        fn msiexec(&self, command: &MsiCommand) -> io::Result<i32> {
            self.commands.borrow_mut().push(command.clone());
            Ok(self.exits.borrow_mut().pop_front().unwrap_or(0))
        }

        fn start(&self, program: &Path) -> io::Result<()> {
            self.started.borrow_mut().push(program.to_owned());
            Ok(())
        }
    }

    fn package(dir: &Path, name: &str, bytes: &[u8]) -> (PathBuf, Installer) {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        let installer = Installer {
            arch: Arch::X64,
            url: format!("https://github.com/arellak/Wisp/releases/download/v0/{name}"),
            sha256: hex::encode(&Sha256::digest(bytes)),
            size: bytes.len() as u64,
        };
        (path, installer)
    }

    fn plan(dir: &Path, steps: Vec<InstallStep>, fallback: Option<InstallStep>) -> InstallPlan {
        InstallPlan {
            version: "0.2.0".to_owned(),
            wait_for_pid: Some(42),
            steps,
            fallback,
            restart: dir.join("bin").join("wispd.exe"),
            log_dir: dir.join("logs"),
            result: dir.join("result.json"),
        }
    }

    fn strings(command: &MsiCommand) -> Vec<String> {
        command
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .chain(command.properties.iter().cloned())
            .collect()
    }

    #[test]
    fn an_upgrade_runs_msiexec_per_user_and_restarts_wispd() {
        let dir = tempfile::tempdir().unwrap();
        let (msi, installer) = package(dir.path(), "Wisp-0.2.0-x64.msi", b"msi");
        let plan = plan(
            dir.path(),
            vec![InstallStep::Install {
                msi: msi.clone(),
                installer,
                properties: Vec::new(),
            }],
            None,
        );
        let runner = FakeRunner::default();
        let result = plan.run(&runner);
        assert_eq!(result.outcome, InstallOutcome::Succeeded);
        assert_eq!(*runner.waited.borrow(), [42]);
        let commands = runner.commands.borrow();
        assert_eq!(
            strings(&commands[0]),
            [
                "/i".to_owned(),
                msi.display().to_string(),
                "/passive".to_owned(),
                "/norestart".to_owned(),
                "/l*v".to_owned(),
                dir.path()
                    .join("logs")
                    .join("msiexec-0.2.0-0.log")
                    .display()
                    .to_string(),
            ],
        );
        assert_eq!(
            *runner.started.borrow(),
            std::slice::from_ref(&plan.restart),
        );
        assert_eq!(InstallResult::load(&plan.result).unwrap(), Some(result));
    }

    #[test]
    fn a_package_changed_since_the_download_is_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let (msi, installer) = package(dir.path(), "Wisp-0.2.0-x64.msi", b"msi");
        fs::write(&msi, b"evil").unwrap();
        let plan = plan(
            dir.path(),
            vec![InstallStep::Install {
                msi,
                installer,
                properties: Vec::new(),
            }],
            None,
        );
        let runner = FakeRunner::default();
        let result = plan.run(&runner);
        assert!(matches!(result.outcome, InstallOutcome::Rejected { .. }));
        assert!(runner.commands.borrow().is_empty());
        assert_eq!(
            runner.started.borrow().len(),
            1,
            "the old wispd starts again",
        );
    }

    #[test]
    fn a_downgrade_removes_first_and_restores_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (current, current_installer) = package(dir.path(), "Wisp-0.2.0-x64.msi", b"new");
        let (older, older_installer) = package(dir.path(), "Wisp-0.1.0-x64.msi", b"old");
        let plan = plan(
            dir.path(),
            vec![
                InstallStep::Remove {
                    msi: current.clone(),
                },
                InstallStep::Install {
                    msi: older.clone(),
                    installer: older_installer,
                    properties: vec![
                        MsiProperty::flag("WISP_AUTOSTART", true),
                        MsiProperty::flag("WISP_USE_CONTEXT", false),
                    ],
                },
            ],
            Some(InstallStep::Install {
                msi: current.clone(),
                installer: current_installer,
                properties: Vec::new(),
            }),
        );
        let runner = FakeRunner::default();
        runner.exits.borrow_mut().extend([0, 1603, 0]);
        let result = plan.run(&runner);
        assert_eq!(result.outcome, InstallOutcome::Failed { exit_code: 1603 });
        let commands = runner.commands.borrow();
        assert_eq!(commands.len(), 3);
        assert_eq!(
            strings(&commands[0])[..2],
            ["/x".to_owned(), current.display().to_string()],
        );
        assert_eq!(
            commands[1].properties,
            ["WISP_AUTOSTART=1", "WISP_USE_CONTEXT=\"\""],
        );
        assert_eq!(
            strings(&commands[2])[..2],
            ["/i".to_owned(), current.display().to_string()],
        );
    }

    /// GH-190.
    #[test]
    fn a_step_that_needs_a_restart_makes_the_plan_need_one() {
        let dir = tempfile::tempdir().unwrap();
        let (current, _) = package(dir.path(), "Wisp-0.2.0-x64.msi", b"new");
        let (older, installer) = package(dir.path(), "Wisp-0.1.0-x64.msi", b"old");
        let install = InstallStep::Install {
            msi: older,
            installer,
            properties: Vec::new(),
        };
        let two_steps = vec![InstallStep::Remove { msi: current }, install.clone()];
        let cases: [(&[i32], Vec<InstallStep>, InstallOutcome); 6] = [
            (&[0], vec![install.clone()], InstallOutcome::Succeeded),
            (
                &[3010],
                vec![install.clone()],
                InstallOutcome::RebootRequired,
            ),
            (&[1641], vec![install], InstallOutcome::RebootRequired),
            (
                &[3010, 0],
                two_steps.clone(),
                InstallOutcome::RebootRequired,
            ),
            (
                &[0, 3010],
                two_steps.clone(),
                InstallOutcome::RebootRequired,
            ),
            (
                &[3010, 1603],
                two_steps,
                InstallOutcome::Failed { exit_code: 1603 },
            ),
        ];
        for (exits, steps, expected) in cases {
            let plan = plan(dir.path(), steps, None);
            let runner = FakeRunner::default();
            runner.exits.borrow_mut().extend(exits.iter().copied());
            let result = plan.run(&runner);
            assert_eq!(result.outcome, expected, "{exits:?}");
            let saved = InstallResult::load(&plan.result).unwrap().unwrap();
            assert_eq!(saved.outcome, expected, "{exits:?}");
            assert_eq!(
                saved.outcome.installed(),
                expected != InstallOutcome::Failed { exit_code: 1603 },
            );
        }
        let json = serde_json::to_string(&InstallOutcome::RebootRequired).unwrap();
        assert_eq!(json, r#"{"status":"reboot_required"}"#);
    }

    #[test]
    fn a_failed_removal_stops_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let (current, _) = package(dir.path(), "Wisp-0.2.0-x64.msi", b"new");
        let (older, installer) = package(dir.path(), "Wisp-0.1.0-x64.msi", b"old");
        let plan = plan(
            dir.path(),
            vec![
                InstallStep::Remove { msi: current },
                InstallStep::Install {
                    msi: older,
                    installer,
                    properties: Vec::new(),
                },
            ],
            None,
        );
        let runner = FakeRunner::default();
        runner.exits.borrow_mut().push_back(1602);
        assert_eq!(plan.run(&runner).outcome, InstallOutcome::Cancelled);
        assert_eq!(runner.commands.borrow().len(), 1);
    }

    #[test]
    fn unsafe_properties_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (msi, installer) = package(dir.path(), "Wisp-0.2.0-x64.msi", b"msi");
        for property in [
            MsiProperty::new("WISP_AUTOSTART", "1 REBOOT=Force"),
            MsiProperty::new("wisp", "1"),
            MsiProperty::new("", "1"),
            MsiProperty::new("X", "\"1\""),
        ] {
            let plan = plan(
                dir.path(),
                vec![InstallStep::Install {
                    msi: msi.clone(),
                    installer: installer.clone(),
                    properties: vec![property],
                }],
                None,
            );
            let runner = FakeRunner::default();
            assert!(matches!(
                plan.run(&runner).outcome,
                InstallOutcome::Rejected { .. },
            ));
            assert!(runner.commands.borrow().is_empty());
        }
    }

    #[test]
    fn exit_codes_map_to_outcomes() {
        assert!(InstallOutcome::from_exit_code(0).installed());
        assert!(InstallOutcome::from_exit_code(3010).installed());
        assert!(InstallOutcome::from_exit_code(1641).installed());
        assert_eq!(
            InstallOutcome::from_exit_code(1602),
            InstallOutcome::Cancelled,
        );
        assert!(!InstallOutcome::from_exit_code(1603).installed());
        assert!(
            InstallOutcome::from_exit_code(1618)
                .to_string()
                .contains("another installation"),
        );
    }

    #[test]
    fn plans_round_trip_through_their_file() {
        let dir = tempfile::tempdir().unwrap();
        let (msi, installer) = package(dir.path(), "Wisp-0.2.0-x64.msi", b"msi");
        let plan = plan(
            dir.path(),
            vec![InstallStep::Install {
                msi,
                installer,
                properties: vec![MsiProperty::flag("WISP_AUTOSTART", true)],
            }],
            None,
        );
        let path = dir.path().join("plan.json");
        plan.save(&path).unwrap();
        assert_eq!(InstallPlan::load(&path).unwrap(), plan);
    }
}
