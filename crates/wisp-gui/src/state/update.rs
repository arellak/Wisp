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
    let current_status = if state.reboot_required.is_some() {
        "running"
    } else {
        "installed"
    };
    let reboot_notice = state.reboot_required.as_deref().map_or_else(String::new, |version| {
        format!(
            "Restart Windows to finish the update. Wisp {version} is installed. Some files were in use and are replaced when Windows restarts.",
        )
    });
    let (stage, version, title, message, notes) = match &state.phase {
        UpdatePhase::Disabled { reason } => (
            UpdateStage::Disabled,
            String::new(),
            format!("{current} is {current_status}"),
            format!("Automatic updates are off: {reason}."),
            String::new(),
        ),
        UpdatePhase::Idle => (
            UpdateStage::Idle,
            String::new(),
            if state.reboot_required.is_some() {
                format!("{current} is running")
            } else {
                format!("{current} is up to date")
            },
            "Wisp checks GitHub Releases once a day.".to_owned(),
            String::new(),
        ),
        UpdatePhase::Checking => (
            UpdateStage::Checking,
            String::new(),
            "Checking for updates…".to_owned(),
            format!("{current} is {current_status}."),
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
        reboot_notice: reboot_notice.into(),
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
    fn restart_notice_tracks_snapshots_independently_of_the_update_phase() {
        let mut wire: Wire = serde_json::from_str(
            r#"{"current":"0.1.0","phase":{"status":"idle"},"reboot_required":"0.2.0"}"#,
        )
        .unwrap();
        let idle = view(Some(&wire), 0);
        assert_eq!(idle.stage, UpdateStage::Idle);
        assert_eq!(idle.title, "Wisp 0.1.0 is running");
        assert_eq!(
            idle.reboot_notice,
            "Restart Windows to finish the update. Wisp 0.2.0 is installed. Some files were in use and are replaced when Windows restarts.",
        );
        assert!(idle.can_check);

        wire.phase = UpdatePhase::Checking;
        let checking = view(Some(&wire), 0);
        assert_eq!(checking.reboot_notice, idle.reboot_notice);
        assert_eq!(checking.stage, UpdateStage::Checking);
        assert_eq!(checking.message, "Wisp 0.1.0 is running.");
        assert!(!checking.can_check);

        wire.phase = UpdatePhase::Available(UpdateOffer {
            version: "0.3.0".to_owned(),
            notes: "Faster starts".to_owned(),
            size: 48_200_000,
            min_distro_version: "0.3.0".to_owned(),
        });
        let offer = view(Some(&wire), 0);
        assert_eq!(offer.reboot_notice, idle.reboot_notice);
        assert_eq!(offer.stage, UpdateStage::Available);
        assert_eq!(offer.version, "0.3.0");

        wire.phase = UpdatePhase::RollbackOffered(RollbackOffer {
            version: "0.0.9".to_owned(),
            message: "The engine did not start".to_owned(),
        });
        let rollback = view(Some(&wire), 0);
        assert_eq!(rollback.reboot_notice, idle.reboot_notice);
        assert_eq!(rollback.stage, UpdateStage::Rollback);
        assert_eq!(rollback.version, "0.0.9");

        let cleared: Wire =
            serde_json::from_str(r#"{"current":"0.2.0","phase":{"status":"idle"}}"#).unwrap();
        let updated = view(Some(&cleared), 0);
        assert!(updated.reboot_notice.is_empty());
        assert_eq!(updated.title, "Wisp 0.2.0 is up to date");
        assert!(view(None, 0).reboot_notice.is_empty());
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
