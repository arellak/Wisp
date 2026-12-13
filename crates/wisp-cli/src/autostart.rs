//! `wisp autostart on|off|status` (#59): wispd's value under `HKCU\…\Run` and
//! `general.start_at_login`, which a running wispd follows as well.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::Serialize;
use wisp_platform::autostart::{
    Approval, Autostart, AutostartStatus, RunKey, RunValueName, Target, UserRunKey,
};

use crate::{
    config,
    output::{Painter, Table, Tone, print, print_json},
    session::Session,
};

#[cfg(windows)]
pub(crate) const DAEMON_EXE: &str = "wispd.exe";
#[cfg(not(windows))]
pub(crate) const DAEMON_EXE: &str = "wispd";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Summary {
    Off,
    On,
    /// Registered, but turned off under Settings > Apps > Startup or in Task Manager.
    TurnedOffInWindows,
    /// Registered by an older Wisp; wispd rewrites it when it starts.
    Outdated,
    AnotherInstall,
    Broken,
}

impl Summary {
    pub fn of(status: &AutostartStatus) -> Self {
        let Some(registered) = &status.registered else {
            return Self::Off;
        };
        if registered.approval == Approval::Disabled {
            return Self::TurnedOffInWindows;
        }
        match registered.target {
            Target::This => Self::On,
            Target::ThisOutdated => Self::Outdated,
            Target::Other => Self::AnotherInstall,
            Target::Missing => Self::Broken,
        }
    }

    fn label(self) -> (Tone, &'static str) {
        match self {
            Self::Off => (Tone::Dim, "off"),
            Self::On => (Tone::Good, "on"),
            Self::TurnedOffInWindows => (Tone::Warn, "turned off in Windows"),
            Self::Outdated => (Tone::Good, "on (older command line)"),
            Self::AnotherInstall => (Tone::Warn, "on, for another Wisp install"),
            Self::Broken => (Tone::Bad, "broken, wispd was moved or removed"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub summary: Summary,
    pub start_at_login: bool,
    pub wispd: PathBuf,
    #[serde(flatten)]
    pub status: AutostartStatus,
}

const TURNED_OFF_HINT: &str = "Windows has Wisp turned off under Settings > Apps > Startup (also Task Manager > Startup apps). Turn it on there; Wisp leaves that choice to you.";

fn hint(report: &Report) -> Option<String> {
    let registered = report.status.registered.as_ref();
    match report.summary {
        Summary::Off if report.start_at_login => Some(
            "general.start_at_login is on, but nothing is registered; run `wisp autostart on`."
                .to_owned(),
        ),
        Summary::TurnedOffInWindows => Some(TURNED_OFF_HINT.to_owned()),
        Summary::AnotherInstall => Some(format!(
            "The entry starts {}. Run `wisp autostart on` to start this install instead.",
            registered.map_or_else(String::new, |r| r.exe.display().to_string()),
        )),
        Summary::Broken => Some(
            "Run `wisp autostart on` to register this install; wispd also repairs the entry when it starts."
                .to_owned(),
        ),
        _ => None,
    }
}

pub fn render(report: &Report, painter: Painter) -> String {
    let (tone, label) = report.summary.label();
    let mut table = Table::default();
    table.row("Start at login", painter.paint(tone, label));
    if let Some(registered) = &report.status.registered {
        table.row("Command", registered.command.clone());
    }
    table.row(
        "Setting",
        format!("general.start_at_login = {}", report.start_at_login),
    );
    let mut out = table.render(painter);
    if let Some(hint) = hint(report) {
        out.push_str(&format!("{} {hint}\n", painter.paint(Tone::Dim, "hint:")));
    }
    out
}

fn daemon_next_to(dir: &Path) -> PathBuf {
    dir.join(DAEMON_EXE)
}

fn checked_name(
    instance: &wisp_ipc::InstanceArgs,
    custom_paths: bool,
    name: RunValueName,
) -> anyhow::Result<RunValueName> {
    anyhow::ensure!(
        name.is_test() || (!custom_paths && *instance == wisp_ipc::InstanceArgs::default()),
        "An isolated instance requires an explicit WISP_AUTOSTART_NAME beginning with WispTest-.",
    );
    Ok(name)
}

pub(crate) fn run_value(session: &Session) -> anyhow::Result<RunValueName> {
    checked_name(
        &session.instance(),
        std::env::var_os("WISP_HOME").is_some() || std::env::var_os("WISP_DISTRO_BUNDLE").is_some(),
        RunValueName::from_env()?,
    )
}

fn entry(session: &Session) -> anyhow::Result<Autostart<UserRunKey>> {
    let exe = std::env::current_exe().context("cannot locate wisp")?;
    let dir = exe.parent().context("cannot locate wisp's folder")?;
    Ok(Autostart::new(
        UserRunKey,
        run_value(session)?,
        daemon_next_to(dir),
    ))
}

fn report<K: RunKey>(entry: &Autostart<K>, status: AutostartStatus, setting: bool) -> Report {
    Report {
        summary: Summary::of(&status),
        start_at_login: setting,
        wispd: entry.exe().to_path_buf(),
        status,
    }
}

async fn store(session: &Session, wanted: bool) -> anyhow::Result<bool> {
    let config = config::modify(session, |current| {
        Ok((current.general.start_at_login != wanted).then(|| {
            let mut updated = current.clone();
            updated.general.start_at_login = wanted;
            updated
        }))
    })
    .await?;
    Ok(config.general.start_at_login)
}

fn show(report: &Report, json: bool) -> anyhow::Result<()> {
    if json {
        return print_json(report);
    }
    print(&render(report, Painter::ansi()));
    Ok(())
}

pub async fn on(session: &Session, json: bool) -> anyhow::Result<()> {
    let entry = entry(session)?;
    let status = entry.enable()?;
    let setting = store(session, true).await?;
    show(&report(&entry, status, setting), json)
}

pub async fn off(session: &Session, json: bool) -> anyhow::Result<()> {
    let entry = entry(session)?;
    entry.disable()?;
    let setting = store(session, false).await?;
    show(&report(&entry, entry.status()?, setting), json)
}

pub async fn status(session: &Session, json: bool) -> anyhow::Result<()> {
    let entry = entry(session)?;
    let setting = config::load(session).await?.general.start_at_login;
    show(&report(&entry, entry.status()?, setting), json)
}

#[cfg(test)]
mod tests {
    use wisp_platform::autostart::{MemoryRunKey, Registered};

    use super::*;

    #[test]
    fn isolated_cli_sessions_require_an_explicit_test_value() {
        use wisp_ipc::InstanceArgs;
        let regular = RunValueName::default();
        let test = RunValueName::new("WispTest-cli").unwrap();
        let normal = InstanceArgs::default();
        assert_eq!(
            checked_name(&normal, false, regular.clone()).unwrap(),
            regular,
        );
        assert!(checked_name(&normal, true, regular.clone()).is_err());
        assert_eq!(checked_name(&normal, true, test.clone()).unwrap(), test);
        for instance in [
            InstanceArgs {
                endpoint: Some("test".into()),
                ..Default::default()
            },
            InstanceArgs {
                docker_pipe: Some("test".into()),
                ..Default::default()
            },
            InstanceArgs {
                distro: Some("wisp-test-cli".into()),
                ..Default::default()
            },
        ] {
            assert!(checked_name(&instance, false, regular.clone()).is_err());
            assert_eq!(checked_name(&instance, false, test.clone()).unwrap(), test);
        }
    }

    fn registered(target: Target, approval: Approval) -> AutostartStatus {
        AutostartStatus {
            name: "Wisp".to_owned(),
            registered: Some(Registered {
                command: r#""C:\Wisp\wispd.exe" --background"#.to_owned(),
                exe: PathBuf::from(r"C:\Wisp\wispd.exe"),
                target,
                approval,
            }),
        }
    }

    fn report_for(status: AutostartStatus, setting: bool) -> Report {
        Report {
            summary: Summary::of(&status),
            start_at_login: setting,
            wispd: PathBuf::from(r"C:\Wisp\wispd.exe"),
            status,
        }
    }

    #[test]
    fn the_summary_puts_the_users_windows_choice_first() {
        let off = AutostartStatus {
            name: "Wisp".to_owned(),
            registered: None,
        };
        assert_eq!(Summary::of(&off), Summary::Off);
        assert_eq!(
            Summary::of(&registered(Target::This, Approval::Unset)),
            Summary::On,
        );
        assert_eq!(
            Summary::of(&registered(Target::This, Approval::Enabled)),
            Summary::On,
        );
        assert_eq!(
            Summary::of(&registered(Target::This, Approval::Disabled)),
            Summary::TurnedOffInWindows,
        );
        assert_eq!(
            Summary::of(&registered(Target::Missing, Approval::Unset)),
            Summary::Broken,
        );
        assert_eq!(
            Summary::of(&registered(Target::Other, Approval::Unset)),
            Summary::AnotherInstall,
        );
    }

    #[test]
    fn status_shows_the_command_and_the_setting() {
        let text = render(
            &report_for(registered(Target::This, Approval::Unset), true),
            Painter::plain(),
        );
        assert_eq!(
            text,
            concat!(
                "Start at login  on\n",
                "Command         \"C:\\Wisp\\wispd.exe\" --background\n",
                "Setting         general.start_at_login = true\n",
            ),
        );
    }

    #[test]
    fn a_value_turned_off_in_windows_says_where_to_turn_it_on() {
        let text = render(
            &report_for(registered(Target::This, Approval::Disabled), true),
            Painter::plain(),
        );
        assert!(text.contains("turned off in Windows"), "{text}");
        assert!(text.contains("Settings > Apps > Startup"), "{text}");
    }

    #[test]
    fn a_setting_without_an_entry_suggests_registering() {
        let off = AutostartStatus {
            name: "Wisp".to_owned(),
            registered: None,
        };
        let text = render(&report_for(off, true), Painter::plain());
        assert!(text.contains("run `wisp autostart on`"), "{text}");
    }

    #[test]
    fn the_report_serializes_for_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let exe = daemon_next_to(dir.path());
        std::fs::write(&exe, b"").unwrap();
        let entry = Autostart::new(MemoryRunKey::default(), RunValueName::default(), exe);
        let status = entry.enable().unwrap();
        let json = serde_json::to_value(report(&entry, status, true)).unwrap();
        assert_eq!(json["summary"], "on");
        assert_eq!(json["start_at_login"], true);
        assert_eq!(json["name"], "Wisp");
        assert_eq!(json["registered"]["target"], "this");
        assert_eq!(json["registered"]["approval"], "unset");
    }
}
