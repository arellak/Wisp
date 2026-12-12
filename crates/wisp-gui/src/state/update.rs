use slint::ComponentHandle;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};
use wisp_ipc::{UpdatePhase, UpdateState as Wire};

use crate::{
    services::{Command, UpdateCommand},
    state::resources::format,
    ui::{AppWindow, EnginePhase, UpdateStage, UpdateState, UpdateView},
};

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

fn checked(state: &Wire, now: i64) -> String {
    state.checked_at.map_or_else(String::new, |at| {
        let at = i64::try_from(at).unwrap_or(i64::MAX);
        format!("Last checked: {}", format::ago(at, now).to_lowercase())
    })
}

pub fn view(state: Option<&Wire>, now: i64) -> UpdateView {
    let Some(state) = state else {
        return UpdateView {
            stage: UpdateStage::Disabled,
            current: wisp_core::VERSION.into(),
            title: "Updates".into(),
            message: "This wispd is older than the app and cannot update itself. Restart Wisp."
                .into(),
            ..UpdateView::default()
        };
    };
    let current = format!("Wisp {}", state.current);
    let (stage, version, title, message, notes) = match &state.phase {
        UpdatePhase::Disabled { reason } => (
            UpdateStage::Disabled,
            String::new(),
            format!("{current} is installed"),
            format!("Automatic updates are off: {reason}."),
            String::new(),
        ),
        UpdatePhase::Idle => (
            UpdateStage::Idle,
            String::new(),
            format!("{current} is up to date"),
            "Wisp checks GitHub Releases once a day.".to_owned(),
            String::new(),
        ),
        UpdatePhase::Checking => (
            UpdateStage::Checking,
            String::new(),
            "Checking for updates…".to_owned(),
            format!("{current} is installed."),
            String::new(),
        ),
        UpdatePhase::Downloading { version } => (
            UpdateStage::Downloading,
            version.clone(),
            format!("Downloading Wisp {version}…"),
            "The package is verified before Wisp offers it.".to_owned(),
            String::new(),
        ),
        UpdatePhase::Available(offer) => (
            UpdateStage::Available,
            offer.version.clone(),
            format!("Wisp {} is available", offer.version),
            format!(
                "Downloaded and verified ({}). You have {current}.",
                megabytes(offer.size),
            ),
            offer.notes.clone(),
        ),
        UpdatePhase::Installing { version } => (
            UpdateStage::Installing,
            version.clone(),
            format!("Installing Wisp {version}…"),
            "Wisp closes and starts again when the installer is done.".to_owned(),
            String::new(),
        ),
        UpdatePhase::Failed { message, .. } => (
            UpdateStage::Failed,
            String::new(),
            "The update did not work".to_owned(),
            message.clone(),
            String::new(),
        ),
        UpdatePhase::RollbackOffered(offer) => (
            UpdateStage::Rollback,
            offer.version.clone(),
            format!("The engine failed after the update to {current}"),
            format!(
                "{}. Go back to Wisp {} to keep working; images, containers and volumes stay.",
                offer.message.trim_end_matches('.'),
                offer.version,
            ),
            String::new(),
        ),
    };
    let can_check = !matches!(
        state.phase,
        UpdatePhase::Checking
            | UpdatePhase::Downloading { .. }
            | UpdatePhase::Installing { .. }
            | UpdatePhase::RollbackOffered(_),
    ) && !matches!(&state.phase, UpdatePhase::Disabled { reason } if !reason.contains("updates.check"));
    UpdateView {
        stage,
        current: state.current.as_str().into(),
        version: version.into(),
        title: title.into(),
        message: message.into(),
        notes: notes.into(),
        checked: checked(state, now).into(),
        can_check,
    }
}

pub fn apply(app: &AppWindow, state: Option<&Wire>) {
    let view = view(state, format::unix_now());
    let installing = view.stage == UpdateStage::Installing;
    app.global::<UpdateState>().set_view(view);
    if installing {
        info!("an update is being installed; the app closes");
        if let Err(error) = slint::quit_event_loop() {
            warn!(error = %error, "cannot close the app for the update");
        }
    }
}

pub fn bind(app: &AppWindow, commands: &UnboundedSender<Command>) {
    let state = app.global::<UpdateState>();
    let send = |build: fn(&AppWindow) -> Option<UpdateCommand>| {
        let commands = commands.clone();
        let weak = app.as_weak();
        move || {
            let Some(command) = weak.upgrade().as_ref().and_then(build) else {
                return;
            };
            if commands.send(Command::Update(command)).is_err() {
                warn!("the IPC thread has stopped");
            }
        }
    };
    state.on_check(send(|_| Some(UpdateCommand::Check)));
    state.on_install(send(|app| {
        let view = app.global::<UpdateState>().get_view();
        (view.stage == UpdateStage::Available).then(|| UpdateCommand::Install {
            version: view.version.to_string(),
            stop_containers: app.get_engine().phase == EnginePhase::Running
                && app.get_container_stats().active > 0,
        })
    }));
    state.on_downgrade(send(|app| {
        let view = app.global::<UpdateState>().get_view();
        (view.stage == UpdateStage::Rollback).then(|| UpdateCommand::Downgrade {
            version: view.version.to_string(),
        })
    }));
}

#[cfg(test)]
mod tests {
    use wisp_core::ErrorCode;
    use wisp_ipc::{RollbackOffer, UpdateOffer};

    use super::*;

    fn state(phase: UpdatePhase) -> Wire {
        Wire {
            current: "0.1.0".to_owned(),
            checked_at: Some(1_000),
            phase,
            reboot_required: None,
        }
    }

    #[test]
    fn an_offer_shows_the_version_size_and_notes() {
        let offer = state(UpdatePhase::Available(UpdateOffer {
            version: "0.2.0".to_owned(),
            notes: "Faster starts".to_owned(),
            size: 48_200_000,
            min_distro_version: "0.2.0".to_owned(),
        }));
        let view = view(Some(&offer), 1_000 + 7_200);
        assert_eq!(view.stage, UpdateStage::Available);
        assert_eq!(view.version, "0.2.0");
        assert_eq!(view.title, "Wisp 0.2.0 is available");
        assert_eq!(
            view.message,
            "Downloaded and verified (48.2 MB). You have Wisp 0.1.0.",
        );
        assert_eq!(view.notes, "Faster starts");
        assert_eq!(view.checked, "Last checked: 2 hours ago");
        assert!(view.can_check);
    }

    #[test]
    fn a_failed_engine_offers_the_previous_version() {
        let rollback = state(UpdatePhase::RollbackOffered(RollbackOffer {
            version: "0.1.0".to_owned(),
            message: "dockerd did not answer within 60s".to_owned(),
        }));
        let view = view(Some(&rollback), 1_000);
        assert_eq!(view.stage, UpdateStage::Rollback);
        assert_eq!(view.version, "0.1.0");
        assert!(
            view.message
                .starts_with("dockerd did not answer within 60s. Go back"),
        );
        assert!(!view.can_check);
    }

    #[test]
    fn checks_are_offered_only_when_wispd_can_run_them() {
        let off = state(UpdatePhase::Disabled {
            reason: "automatic checks are off (updates.check = false)".to_owned(),
        });
        assert!(view(Some(&off), 0).can_check);
        let unsupported = state(UpdatePhase::Disabled {
            reason: "this build has no update key".to_owned(),
        });
        assert!(!view(Some(&unsupported), 0).can_check);
        assert!(!view(Some(&state(UpdatePhase::Checking)), 0).can_check);
        let failed = state(UpdatePhase::Failed {
            code: ErrorCode::UpdateRejected,
            message: "the update manifest's signature does not verify".to_owned(),
        });
        let view_failed = view(Some(&failed), 0);
        assert_eq!(view_failed.stage, UpdateStage::Failed);
        assert!(view_failed.can_check);
        let old = view(None, 0);
        assert_eq!(old.stage, UpdateStage::Disabled);
        assert!(!old.can_check);
    }
}
