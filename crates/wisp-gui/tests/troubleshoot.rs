#![allow(clippy::unwrap_used)]

mod common;

use std::path::PathBuf;

use common::{Recorded, check, headless, render, snapshot_dir, start};
use slint::{ComponentHandle, Model};
use wisp_core::EngineState;
use wisp_doctor::{
    Report,
    bundle::Bundle,
    evaluate,
    fixtures::{healthy, with_docker_desktop_running},
};
use wisp_gui::{
    services::{TroubleshootUpdate, Update},
    state::{store, troubleshoot::fixes},
    ui::{CheckFix, Page, TroubleshootData},
};

#[test]
fn troubleshoot_shows_checks_fixes_and_the_bundle() {
    let window = headless(1180, 720);
    let (app, context) = common::window(&Recorded::default());
    app.show().unwrap();
    start(&app, &context, EngineState::Running);
    app.set_page(Page::Troubleshoot);
    let snapshots = snapshot_dir();
    let troubleshoot = app.global::<TroubleshootData>();

    store::apply(
        &app,
        &context,
        Update::Troubleshoot(TroubleshootUpdate::Checking),
    );
    assert!(troubleshoot.get_doctor().running);
    check(
        &render(&window),
        "troubleshoot-checking",
        snapshots.as_deref(),
    );

    let facts = with_docker_desktop_running();
    store::apply(
        &app,
        &context,
        Update::Troubleshoot(TroubleshootUpdate::Checked {
            report: Box::new(Report::new(evaluate(&facts))),
            fixes: fixes(&facts),
        }),
    );
    store::apply(
        &app,
        &context,
        Update::Troubleshoot(TroubleshootUpdate::Bundled(Ok(Bundle {
            path: PathBuf::from(r"C:\Wisp\diag\wisp-diag-20261211-143005.zip"),
            entries: vec!["README.txt".to_owned()],
            problems: Vec::new(),
        }))),
    );
    let checks = troubleshoot.get_checks();
    assert_eq!(
        checks.row_count(),
        Report::new(evaluate(&healthy())).checks.len(),
    );
    assert!(checks.iter().any(|row| row.fix == CheckFix::UseContext));
    let doctor = troubleshoot.get_doctor();
    assert!(!doctor.running && doctor.ran);
    assert_eq!(doctor.summary, "6 warnings");
    assert_eq!(troubleshoot.get_bundle().entries, "1 file");
    check(&render(&window), "troubleshoot", snapshots.as_deref());
}
