//! The login entry as Windows sees it. wispd writes the `Run` value when `start_at_login`
//! changes; the app only reads it, and never touches `StartupApproved` (#59).

use std::path::PathBuf;

use wisp_platform::autostart::{
    Approval, Autostart, AutostartError, AutostartStatus, RunKey, RunValueName, Target, UserRunKey,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Success,
    Warning,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupView {
    pub label: String,
    pub hint: String,
    pub tone: Tone,
}

impl StartupView {
    fn new(label: &str, hint: impl Into<String>, tone: Tone) -> Self {
        Self {
            label: label.to_owned(),
            hint: hint.into(),
            tone,
        }
    }

    pub fn unknown() -> Self {
        Self::new("Unknown", "", Tone::Neutral)
    }
}

pub const TURNED_OFF_IN_WINDOWS: &str = "Turned off in Windows";
const TURNED_OFF_HINT: &str = "Windows has Wisp turned off under Settings > Apps > Startup (also \
     Task Manager > Startup apps). Turn it on there; Wisp leaves that choice to you.";

pub fn view(status: Result<&AutostartStatus, &AutostartError>, setting: bool) -> StartupView {
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            return StartupView::new(
                "Cannot read the login entry",
                error.to_string(),
                Tone::Danger,
            );
        }
    };
    let Some(registered) = &status.registered else {
        return if setting {
            StartupView::new(
                "Not registered yet",
                "wispd registers the login entry when the setting is saved while it runs.",
                Tone::Warning,
            )
        } else {
            StartupView::new("Off", "", Tone::Neutral)
        };
    };
    if registered.approval == Approval::Disabled {
        return StartupView::new(TURNED_OFF_IN_WINDOWS, TURNED_OFF_HINT, Tone::Warning);
    }
    match registered.target {
        Target::This => StartupView::new(
            "On",
            "Windows starts wispd in the background at login.",
            Tone::Success,
        ),
        Target::ThisOutdated => StartupView::new(
            "On, older command line",
            "wispd updates the entry when it starts.",
            Tone::Success,
        ),
        Target::Other => StartupView::new(
            "On, for another Wisp install",
            format!("The entry starts {}.", registered.exe.display()),
            Tone::Warning,
        ),
        Target::Missing => StartupView::new(
            "Broken",
            "The entry points to a wispd that was moved or removed; wispd repairs it when it starts.",
            Tone::Danger,
        ),
    }
}

/// Reads the login entry of the wispd next to the app.
pub struct StartupProbe(Box<dyn Fn() -> Result<AutostartStatus, AutostartError>>);

impl StartupProbe {
    pub fn new<K: RunKey + 'static>(entry: Autostart<K>) -> Self {
        Self(Box::new(move || entry.status()))
    }

    /// `None` when `WISP_AUTOSTART_NAME` names a value Wisp does not own.
    pub fn for_user(wispd: PathBuf) -> Option<Self> {
        let name = RunValueName::from_env().ok()?;
        Some(Self::new(Autostart::new(UserRunKey, name, wispd)))
    }

    pub fn read(&self, setting: bool) -> StartupView {
        view((self.0)().as_ref(), setting)
    }
}

#[cfg(test)]
mod tests {
    use wisp_platform::autostart::MemoryRunKey;

    use super::*;

    fn probe(key: &MemoryRunKey, exe: PathBuf) -> StartupProbe {
        let name = RunValueName::new("WispTest-gui-settings").unwrap();
        StartupProbe::new(Autostart::new(key.clone(), name, exe))
    }

    #[test]
    fn the_view_follows_the_run_value_and_windows_choice() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("wispd.exe");
        std::fs::write(&exe, b"").unwrap();
        let key = MemoryRunKey::default();
        let probe = probe(&key, exe.clone());

        assert_eq!(probe.read(false).label, "Off");
        assert_eq!(probe.read(true).tone, Tone::Warning);

        let command = format!("\"{}\" --background", exe.display());
        key.set_command(
            &RunValueName::new("WispTest-gui-settings").unwrap(),
            &command,
        )
        .unwrap();
        let on = probe.read(true);
        assert_eq!((on.label.as_str(), on.tone), ("On", Tone::Success));

        key.set_approval_flags("WispTest-gui-settings", &[3, 0, 0, 0]);
        let off = probe.read(true);
        assert_eq!(off.label, TURNED_OFF_IN_WINDOWS);
        assert!(off.hint.contains("Settings > Apps > Startup"));

        key.set_approval_flags("WispTest-gui-settings", &[2, 0, 0, 0]);
        assert_eq!(probe.read(true).label, "On");

        std::fs::remove_file(&exe).unwrap();
        assert_eq!(probe.read(true).tone, Tone::Danger);
    }
}
