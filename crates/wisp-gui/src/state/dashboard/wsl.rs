use std::{io, thread};

use slint::ComponentHandle;
use wisp_core::{EngineState, ErrorCode};

use crate::ui::{AppWindow, DashboardData, WslSetup};

pub(crate) fn engine_changed(app: &AppWindow, engine: Option<&EngineState>) {
    let data = app.global::<DashboardData>();
    let missing = matches!(
        engine,
        Some(EngineState::Failed {
            code: ErrorCode::WslMissing,
            ..
        }),
    );
    data.set_wsl_missing(missing);
    if !missing && data.get_wsl_setup() != WslSetup::Installing {
        data.set_wsl_setup(WslSetup::Idle);
        data.set_wsl_message("".into());
    }
}

fn can_install(missing: bool, setup: WslSetup) -> bool {
    missing && setup == WslSetup::Confirming
}

pub(super) fn bind(app: &AppWindow) {
    let weak = app.as_weak();
    app.global::<DashboardData>().on_install_wsl(move || {
        let Some(app) = weak.upgrade() else { return };
        let data = app.global::<DashboardData>();
        if !can_install(data.get_wsl_missing(), data.get_wsl_setup()) {
            return;
        }
        data.set_wsl_setup(WslSetup::Installing);
        data.set_wsl_message("Waiting for Windows to install WSL…".into());
        let weak = app.as_weak();
        let worker = thread::Builder::new()
            .name("wisp-wsl-setup".to_owned())
            .spawn(move || {
                let result = wisp_platform::wsl::install_wsl();
                let _ = weak.upgrade_in_event_loop(move |app| finish(&app, result));
            });
        if let Err(error) = worker {
            finish(&app, Err(error));
        }
    });
}

fn finish(app: &AppWindow, result: io::Result<()>) {
    let data = app.global::<DashboardData>();
    let (state, message) = if data.get_wsl_missing() {
        outcome(result)
    } else {
        (WslSetup::Idle, String::new())
    };
    data.set_wsl_setup(state);
    data.set_wsl_message(message.into());
}

fn outcome(result: io::Result<()>) -> (WslSetup, String) {
    match result {
        Ok(()) => (
            WslSetup::Restart,
            "WSL setup finished. Restart Windows, then start the Wisp engine again.".to_owned(),
        ),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => (
            WslSetup::Idle,
            "WSL setup was cancelled. You can try again when ready.".to_owned(),
        ),
        Err(error) => (WslSetup::Idle, format!("Could not install WSL. {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_requires_a_current_offer_and_confirmation() {
        assert!(can_install(true, WslSetup::Confirming));
        assert!(!can_install(false, WslSetup::Confirming));
        assert!(!can_install(true, WslSetup::Idle));
        assert!(!can_install(true, WslSetup::Installing));
        assert!(!can_install(true, WslSetup::Restart));
    }

    #[test]
    fn setup_only_requests_a_restart_on_success() {
        let (state, message) = outcome(Ok(()));
        assert_eq!(state, WslSetup::Restart);
        assert!(message.contains("Restart Windows"));

        let (state, message) = outcome(Err(io::ErrorKind::Interrupted.into()));
        assert_eq!(state, WslSetup::Idle);
        assert!(message.contains("cancelled"));

        let (state, message) = outcome(Err(io::Error::other("setup failed")));
        assert_eq!(state, WslSetup::Idle);
        assert!(message.contains("setup failed"));
    }
}
