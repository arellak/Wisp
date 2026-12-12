//! The Docker Desktop migration wizard (GH-57): Detect, Choose, Migrate and Finish over the
//! migration service.

pub mod text;
pub mod wizard;

use std::{
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};
use wisp_migrate::run::ItemKind;

use crate::{
    services::migration::{MigrationCommand, MigrationSink, MigrationUpdate},
    ui::{AppWindow, MigrationData, MigrationNoteAction, MigrationStep, Page},
};
pub use wizard::Wizard;

pub type SharedWizard = Arc<Mutex<Wizard>>;

fn lock(wizard: &SharedWizard) -> MutexGuard<'_, Wizard> {
    wizard.lock().unwrap_or_else(PoisonError::into_inner)
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

/// Hands updates from the service's thread to the window's.
pub fn sink(app: &AppWindow, wizard: SharedWizard) -> MigrationSink {
    let weak = app.as_weak();
    Arc::new(move |update| {
        let weak = weak.clone();
        let wizard = wizard.clone();
        if let Err(error) = slint::invoke_from_event_loop(move || {
            if let Some(app) = weak.upgrade() {
                apply(&app, &mut lock(&wizard), update);
            }
        }) {
            debug!(error = %error, "the window is gone, dropping a migration update");
        }
    })
}

pub fn bind(app: &AppWindow, wizard: SharedWizard, commands: UnboundedSender<MigrationCommand>) {
    let data = app.global::<MigrationData>();
    let send = Rc::new(move |command: MigrationCommand| {
        if commands.send(command).is_err() {
            warn!("the migration service has stopped");
        }
    });

    let (on, window) = (send.clone(), app.as_weak());
    data.on_open(move || {
        let Some(app) = window.upgrade() else {
            return;
        };
        app.set_page(Page::Migrate);
        if app.global::<MigrationData>().get_step() != MigrationStep::Running {
            on(MigrationCommand::Detect { fresh: false });
        }
    });
    let on = send.clone();
    data.on_detect(move |fresh| on(MigrationCommand::Detect { fresh }));
    for kind in [ItemKind::Image, ItemKind::Volume, ItemKind::Container] {
        let (shared, window) = (wizard.clone(), app.as_weak());
        let on_toggle = move |index: i32, selected: bool| {
            if let (Some(app), Ok(index)) = (window.upgrade(), usize::try_from(index)) {
                toggle(&app, &mut lock(&shared), kind, index, selected);
            }
        };
        match kind {
            ItemKind::Image => data.on_toggle_image(on_toggle),
            ItemKind::Volume => data.on_toggle_volume(on_toggle),
            ItemKind::Container => data.on_toggle_container(on_toggle),
        }
    }
    let (shared, window) = (wizard.clone(), app.as_weak());
    data.on_toggle_credentials(move |selected| {
        if let Some(app) = window.upgrade() {
            let mut wizard = lock(&shared);
            wizard.switch_credentials = selected && wizard.credentials;
            sync_selection(&app, &wizard);
        }
    });
    let (shared, window) = (wizard.clone(), app.as_weak());
    data.on_toggle_settings(move |selected| {
        if let Some(app) = window.upgrade() {
            let mut wizard = lock(&shared);
            wizard.apply_settings = selected && wizard.settings_work;
            sync_selection(&app, &wizard);
        }
    });
    let (on, shared) = (send.clone(), wizard);
    data.on_start(move || {
        let wizard = lock(&shared);
        if wizard.can_start() {
            on(MigrationCommand::Start(wizard.choices()));
        }
    });
    let on = send.clone();
    data.on_cancel(move || on(MigrationCommand::Cancel));
    let on = send.clone();
    data.on_retry(move || on(MigrationCommand::Retry));
    data.on_note_action(move |action| match action {
        MigrationNoteAction::UseContext => send(MigrationCommand::UseWispContext),
        MigrationNoteAction::None => {}
    });
}

fn toggle(app: &AppWindow, wizard: &mut Wizard, kind: ItemKind, index: usize, selected: bool) {
    let Some(row) = wizard.toggle(kind, index, selected).map(|item| item.row()) else {
        return;
    };
    let data = app.global::<MigrationData>();
    match kind {
        ItemKind::Image => data.get_images().set_row_data(index, row),
        ItemKind::Volume => data.get_volumes().set_row_data(index, row),
        ItemKind::Container => data.get_containers().set_row_data(index, row),
    }
    sync_selection(app, wizard);
}

fn sync_selection(app: &AppWindow, wizard: &Wizard) {
    let data = app.global::<MigrationData>();
    data.set_image_count(wizard.count(ItemKind::Image).into());
    data.set_volume_count(wizard.count(ItemKind::Volume).into());
    data.set_container_count(wizard.count(ItemKind::Container).into());
    data.set_apply_settings(wizard.apply_settings);
    data.set_switch_credentials(wizard.switch_credentials);
    data.set_space(wizard.space_summary());
    data.set_can_start(wizard.can_start());
}

fn sync_progress(app: &AppWindow, wizard: &Wizard) {
    let data = app.global::<MigrationData>();
    data.set_progress(model(
        wizard
            .progress
            .iter()
            .map(wizard::ProgressItem::row)
            .collect(),
    ));
}

pub fn apply(app: &AppWindow, wizard: &mut Wizard, update: MigrationUpdate) {
    let data = app.global::<MigrationData>();
    match update {
        MigrationUpdate::Offer(offer) => data.set_offer(offer),
        MigrationUpdate::Detecting => data.set_step(MigrationStep::Detecting),
        MigrationUpdate::Unavailable(unavailable) => {
            let (block, summary) = text::blocked(&unavailable);
            data.set_block(block);
            data.set_blocked(summary);
            data.set_found(model(text::found_without_engine(&unavailable)));
            data.set_step(MigrationStep::Unavailable);
        }
        MigrationUpdate::Planned(review) => {
            wizard.planned(&review);
            data.set_images(model(wizard.images.iter().map(|i| i.row()).collect()));
            data.set_volumes(model(wizard.volumes.iter().map(|i| i.row()).collect()));
            data.set_containers(model(wizard.containers.iter().map(|i| i.row()).collect()));
            data.set_credentials(wizard.credentials);
            data.set_found(model(text::found(
                &review.plan,
                review.installation.as_ref(),
            )));
            data.set_warnings(model(text::warnings(
                &review.plan,
                review.settings.as_ref(),
            )));
            data.set_settings(model(
                review
                    .settings
                    .as_ref()
                    .map(text::settings)
                    .unwrap_or_default(),
            ));
            data.set_settings_apply_possible(wizard.settings_work);
            data.set_notes(model(text::notes(&review.notes, false)));
            data.set_block(crate::ui::MigrationBlock::None);
            sync_selection(app, wizard);
            sync_progress(app, wizard);
            data.set_step(MigrationStep::Review);
        }
        MigrationUpdate::Running(work) => {
            wizard.running(work);
            sync_progress(app, wizard);
            data.set_summary(wizard.running_summary());
            data.set_can_retry(false);
            data.set_step(MigrationStep::Running);
        }
        MigrationUpdate::Progress(progress) => {
            if let Some(index) = wizard.progress(progress) {
                data.get_progress()
                    .set_row_data(index, wizard.progress[index].row());
                data.set_summary(wizard.running_summary());
            }
        }
        MigrationUpdate::Finished(finish) => {
            let incomplete = finish.incomplete();
            data.set_summary(text::finished(&finish));
            data.set_can_retry(incomplete);
            data.set_settings(model(
                finish
                    .settings
                    .as_ref()
                    .map(text::settings_result)
                    .unwrap_or_default()
                    .into_iter()
                    .chain(
                        finish
                            .credentials
                            .as_ref()
                            .and_then(text::credentials_result),
                    )
                    .collect(),
            ));
            data.set_notes(model(text::notes(&finish.notes, true)));
            if !incomplete {
                data.set_offer(false);
            }
            data.set_step(MigrationStep::Finished);
        }
        MigrationUpdate::Failed(error) => {
            wizard.stopped();
            sync_progress(app, wizard);
            data.set_summary(text::run_failed(&error));
            data.set_can_retry(true);
            data.set_step(MigrationStep::Finished);
        }
        MigrationUpdate::Cancelled => {
            wizard.stopped();
            sync_progress(app, wizard);
            data.set_summary(text::cancelled());
            data.set_can_retry(true);
            data.set_step(MigrationStep::Finished);
        }
        MigrationUpdate::ContextSwitched(result) => {
            let mut notes: Vec<_> = data.get_notes().iter().collect();
            text::context_switched(&mut notes, result.map_err(|error| error.to_string()));
            data.set_notes(model(notes));
        }
    }
}
