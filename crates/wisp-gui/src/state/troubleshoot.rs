use slint::{ComponentHandle, ModelRc, VecModel};
use std::rc::Rc;
use wisp_doctor::{Check, CheckId, Facts, Report, Status, bundle::Bundle, context::Source};

use crate::{
    services::TroubleshootUpdate,
    state::{about, dashboard},
    ui::{AppWindow, BundleState, CheckFix, CheckRow, DoctorState, StatusTone, TroubleshootData},
};

/// Which findings the app can repair by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fixes {
    /// docker's context comes from config.json, not from an environment variable the app
    /// cannot change for other processes.
    pub context: bool,
}

pub fn fixes(facts: &Facts) -> Fixes {
    Fixes {
        context: facts.context.as_ref().is_ok_and(|report| {
            !matches!(
                report.source,
                Source::DockerHostEnv | Source::DockerContextEnv,
            )
        }),
    }
}

pub fn tone(status: Status) -> StatusTone {
    match status {
        Status::Ok => StatusTone::Success,
        Status::Skipped => StatusTone::Neutral,
        Status::Warn => StatusTone::Warning,
        Status::Error => StatusTone::Danger,
    }
}

fn label(status: Status) -> &'static str {
    match status {
        Status::Ok => "OK",
        Status::Skipped => "Skipped",
        Status::Warn => "Warning",
        Status::Error => "Error",
    }
}

pub fn fix_for(check: &Check, fixes: Fixes) -> (CheckFix, &'static str) {
    match (check.id, check.status) {
        (_, Status::Ok | Status::Skipped) => (CheckFix::None, ""),
        (CheckId::DockerContext, _) if fixes.context => (CheckFix::UseContext, "Use wisp context"),
        (CheckId::Daemon, Status::Warn) => (CheckFix::StartDaemon, "Start wispd"),
        (CheckId::Engine | CheckId::EnginePing, Status::Error) => {
            (CheckFix::RestartEngine, "Restart engine")
        }
        _ => (CheckFix::None, ""),
    }
}

pub fn check_rows(report: &Report, fixes: Fixes) -> Vec<CheckRow> {
    report
        .checks
        .iter()
        .map(|check| {
            let (fix, fix_label) = fix_for(check, fixes);
            CheckRow {
                title: check.title.into(),
                status: label(check.status).into(),
                tone: tone(check.status),
                summary: check.summary.as_str().into(),
                hint: check.hint.as_deref().unwrap_or_default().into(),
                fix,
                fix_label: fix_label.into(),
            }
        })
        .collect()
}

fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        format!("1 {word}")
    } else {
        format!("{count} {word}s")
    }
}

pub fn summary(report: &Report) -> String {
    match (report.counts.error, report.counts.warn) {
        (0, 0) => "No problems found".to_owned(),
        (0, warn) => plural(warn, "warning"),
        (error, 0) => plural(error, "error"),
        (error, warn) => format!("{}, {}", plural(error, "error"), plural(warn, "warning")),
    }
}

pub fn bundle_state(bundle: &Result<Bundle, String>) -> BundleState {
    match bundle {
        Ok(bundle) => BundleState {
            running: false,
            path: bundle.path.display().to_string().into(),
            entries: plural(bundle.entries.len(), "file").into(),
            error: "".into(),
        },
        Err(error) => BundleState {
            running: false,
            path: "".into(),
            entries: "".into(),
            error: format!("Could not write the bundle: {error}").into(),
        },
    }
}

pub fn apply(app: &AppWindow, update: TroubleshootUpdate) {
    let data = app.global::<TroubleshootData>();
    match update {
        TroubleshootUpdate::Checking => {
            let mut doctor = data.get_doctor();
            doctor.running = true;
            data.set_doctor(doctor);
        }
        TroubleshootUpdate::Checked { report, fixes } => {
            data.set_checks(ModelRc::from(Rc::new(VecModel::from(check_rows(
                &report, fixes,
            )))));
            data.set_doctor(DoctorState {
                running: false,
                ran: true,
                summary: summary(&report).into(),
                tone: tone(report.status),
            });
        }
        TroubleshootUpdate::Bundling => data.set_bundle(BundleState {
            running: true,
            path: "".into(),
            entries: "".into(),
            error: "".into(),
        }),
        TroubleshootUpdate::Bundled(bundle) => data.set_bundle(bundle_state(&bundle)),
        TroubleshootUpdate::DockerDesktop(running) => dashboard::set_coexistence(app, &running),
        TroubleshootUpdate::DistroRelease(release) => about::apply_release(app, release.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use wisp_doctor::{
        evaluate,
        fixtures::{healthy, with_docker_desktop_running},
    };

    use super::*;

    #[test]
    fn a_healthy_machine_offers_no_fixes() {
        let facts = healthy();
        let report = Report::new(evaluate(&facts));
        let rows = check_rows(&report, fixes(&facts));
        assert_eq!(rows.len(), report.checks.len());
        assert!(rows.iter().all(|row| row.fix == CheckFix::None));
        assert!(rows.iter().all(|row| row.status == "OK"));
        assert_eq!(summary(&report), "No problems found");
    }

    #[test]
    fn a_foreign_context_from_config_json_can_be_switched() {
        let facts = with_docker_desktop_running();
        let report = Report::new(evaluate(&facts));
        let rows = check_rows(&report, fixes(&facts));
        let context = rows
            .iter()
            .find(|row| row.title == "docker context")
            .unwrap();
        assert_eq!(context.fix, CheckFix::UseContext);
        assert_eq!(context.tone, StatusTone::Warning);
        assert!(
            context.hint.contains("wisp context use"),
            "{}",
            context.hint,
        );
        assert_eq!(summary(&report), "6 warnings");
    }

    #[test]
    fn an_environment_override_is_not_offered_as_a_fix() {
        let mut facts = with_docker_desktop_running();
        if let Ok(context) = &mut facts.context {
            context.source = Source::DockerHostEnv;
        }
        let fixes = fixes(&facts);
        assert!(!fixes.context);
        let report = Report::new(evaluate(&facts));
        assert!(
            check_rows(&report, fixes)
                .iter()
                .all(|row| row.fix != CheckFix::UseContext),
        );
    }

    #[test]
    fn daemon_and_engine_problems_offer_their_repair() {
        let mut facts = healthy();
        facts.daemon = wisp_doctor::facts::DaemonFacts::NotRunning;
        let report = Report::new(evaluate(&facts));
        let daemon = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::Daemon)
            .unwrap();
        assert_eq!(
            fix_for(daemon, Fixes::default()),
            (CheckFix::StartDaemon, "Start wispd"),
        );
        let failed = Check {
            id: CheckId::Engine,
            title: "Engine",
            status: Status::Error,
            summary: "failed".to_owned(),
            hint: None,
        };
        assert_eq!(
            fix_for(&failed, Fixes::default()).0,
            CheckFix::RestartEngine,
        );
        assert_eq!(summary(&Report::new(vec![failed])), "1 error");
    }

    #[test]
    fn bundles_show_their_path_or_the_error() {
        let state = bundle_state(&Ok(Bundle {
            path: PathBuf::from(r"C:\Wisp\diag\wisp-diag-1.zip"),
            entries: vec!["README.txt".to_owned(), "doctor.json".to_owned()],
            problems: Vec::new(),
        }));
        assert_eq!(state.path, r"C:\Wisp\diag\wisp-diag-1.zip");
        assert_eq!(state.entries, "2 files");
        let failed = bundle_state(&Err("disk full".to_owned()));
        assert_eq!(failed.error, "Could not write the bundle: disk full");
    }
}
