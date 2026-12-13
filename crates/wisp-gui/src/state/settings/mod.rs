//! The Settings page (#53): every `config.toml` setting, checked like wispd checks it, saved
//! over IPC, with what each change does to the running engine.

pub mod daemon;
pub mod field;
pub mod form;
pub mod model;
pub mod startup;
pub mod verdict;

use std::{cell::RefCell, collections::BTreeMap, rc::Rc, time::Duration};

use slint::{ComponentHandle, Model, ModelNotify, ModelRc, ModelTracker, Timer, VecModel};
use wisp_core::{ByteSize, Config, resources::DEFAULT_MEMORY_MAX_MIN};

use crate::{
    services::{ConfigChange, SettingsRequest, docker::Request},
    state::{bindings::Requests, dashboard, store::theme_preference},
    ui::{
        self, AppWindow, ApplyState, EditableEntry, LockedEntry, RestartNotice, SettingKey,
        SettingValue, SettingsData, StartupState, StatusTone, ToastAction, ToastData,
    },
};
use field::{Choices, Field};
use form::{Draft, Edit, FormErrors};
use model::SettingsModel;
use startup::{StartupProbe, Tone};
use verdict::{Change, Outcome, Verdict};

/// wispd writes the login entry after it saved the config; read it again after that.
const STARTUP_RECHECK: Duration = Duration::from_millis(750);

/// The page's state. It is the model behind the daemon.json rows, so updates from the services
/// find it through the `SettingsData` global.
pub struct SettingsStore {
    model: RefCell<SettingsModel>,
    startup: Option<StartupProbe>,
    effective_memory: RefCell<Option<u64>>,
    rows: RefCell<Vec<EditableEntry>>,
    notify: ModelNotify,
}

impl Model for SettingsStore {
    type Data = EditableEntry;

    fn row_count(&self) -> usize {
        self.rows.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        self.rows.borrow().get(row).cloned()
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SettingsStore {
    fn sync_rows(&self, rows: Vec<EditableEntry>) {
        let mut current = self.rows.borrow_mut();
        if current.len() != rows.len() {
            *current = rows;
            drop(current);
            self.notify.reset();
            return;
        }
        let changed: Vec<usize> = (0..rows.len())
            .filter(|&index| current[index] != rows[index])
            .collect();
        *current = rows;
        drop(current);
        for index in changed {
            self.notify.row_changed(index);
        }
    }
}

fn with<T>(app: &AppWindow, f: impl FnOnce(&SettingsStore) -> T) -> Option<T> {
    let entries = app.global::<SettingsData>().get_daemon_entries();
    entries.as_any().downcast_ref::<SettingsStore>().map(f)
}

pub fn field(key: SettingKey) -> Field {
    match key {
        SettingKey::StartAtLogin => Field::StartAtLogin,
        SettingKey::Theme => Field::Theme,
        SettingKey::Telemetry => Field::Telemetry,
        SettingKey::Notifications => Field::Notifications,
        SettingKey::Tray => Field::Tray,
        SettingKey::NotifyIdleStop => Field::NotifyIdleStop,
        SettingKey::UpdateCheck => Field::UpdateCheck,
        SettingKey::UpdateChannel => Field::UpdateChannel,
        SettingKey::LazyStart => Field::LazyStart,
        SettingKey::EngineAtLogin => Field::EngineAtLogin,
        SettingKey::KeepRunning => Field::KeepRunning,
        SettingKey::IdleTimeout => Field::IdleTimeout,
        SettingKey::StartTimeout => Field::StartTimeout,
        SettingKey::Transport => Field::Transport,
        SettingKey::MemoryMax => Field::MemoryMax,
        SettingKey::MemoryHigh => Field::MemoryHigh,
        SettingKey::SwapMax => Field::SwapMax,
        SettingKey::Cpus => Field::Cpus,
        SettingKey::Reclaim => Field::Reclaim,
        SettingKey::ManageContext => Field::ManageContext,
        SettingKey::DefaultPipe => Field::DefaultPipe,
        SettingKey::HostInternal => Field::HostInternal,
        SettingKey::FileEvents => Field::FileEvents,
        SettingKey::FirewallBackend => Field::FirewallBackend,
    }
}

fn on(value: bool) -> SettingValue {
    SettingValue {
        on: value,
        ..SettingValue::default()
    }
}

fn text(value: &str) -> SettingValue {
    SettingValue {
        text: value.into(),
        ..SettingValue::default()
    }
}

fn choice<T: Choices>(value: T) -> SettingValue {
    SettingValue {
        choice: i32::try_from(value.index()).unwrap_or_default(),
        ..SettingValue::default()
    }
}

fn base_value(draft: &Draft, field: Field) -> SettingValue {
    match field {
        Field::StartAtLogin => on(draft.start_at_login),
        Field::Theme => choice(draft.theme),
        Field::Telemetry => on(draft.telemetry),
        Field::Notifications => on(draft.notifications),
        Field::Tray => on(draft.tray),
        Field::NotifyIdleStop => on(draft.notify_idle_stop),
        Field::UpdateCheck => on(draft.update_check),
        Field::UpdateChannel => choice(draft.update_channel),
        Field::LazyStart => on(draft.lazy_start),
        Field::EngineAtLogin => on(draft.engine_at_login),
        Field::KeepRunning => on(draft.keep_running),
        Field::IdleTimeout => text(&draft.idle_timeout),
        Field::StartTimeout => text(&draft.start_timeout),
        Field::Transport => choice(draft.transport),
        Field::MemoryMax => text(&draft.memory_max),
        Field::MemoryHigh => text(&draft.memory_high),
        Field::SwapMax => text(&draft.swap_max),
        Field::Cpus => text(&draft.cpus),
        Field::Reclaim => choice(draft.reclaim),
        Field::ManageContext => on(draft.manage_context),
        Field::DefaultPipe => on(draft.default_pipe),
        Field::HostInternal => on(draft.host_internal),
        Field::FileEvents => on(draft.file_events),
        Field::FirewallBackend => choice(draft.firewall_backend()),
        Field::Daemon => SettingValue::default(),
    }
}

/// Everything the page shows about the edits, computed once per change.
pub struct View {
    pub form: ui::SettingsForm,
    pub rows: Vec<EditableEntry>,
    pub daemon_error: String,
    pub daemon_note: String,
    pub daemon_preview: String,
    pub apply: ApplyState,
    pub restart: RestartNotice,
}

fn notes(changes: &[Change], model: &SettingsModel) -> BTreeMap<Field, Outcome> {
    changes
        .iter()
        .map(|change| (change.field, verdict::outcome(change.apply, model.engine())))
        .collect()
}

fn restart_notice(verdict: &Verdict, pending: bool) -> RestartNotice {
    RestartNotice {
        engine: pending && verdict.needs_engine_restart(),
        engine_text: format!(
            "Saved. The running engine keeps its old {} until it restarts.",
            verdict.engine_restart.join(", "),
        )
        .into(),
        daemon_text: if verdict.next_daemon_start.is_empty() {
            "".into()
        } else {
            format!(
                "Saved. {} apply when wispd starts again (Troubleshoot > Restart wispd).",
                verdict.next_daemon_start.join(", "),
            )
            .into()
        },
    }
}

pub fn view(model: &SettingsModel) -> View {
    let (config, errors) = model.check();
    let changes = verdict::changes(model.saved(), &config);
    let notes = notes(&changes, model);
    let value = |field: Field| {
        let mut value = base_value(model.draft(), field);
        if let Some(error) = errors.field(field) {
            value.error = error.into();
        } else if let Some(outcome) = notes.get(&field) {
            value.note = outcome.note().into();
            value.restart = *outcome == Outcome::NeedsEngineRestart;
        }
        value
    };
    let form = ui::SettingsForm {
        start_at_login: value(Field::StartAtLogin),
        theme: value(Field::Theme),
        telemetry: value(Field::Telemetry),
        notifications: value(Field::Notifications),
        tray: value(Field::Tray),
        notify_idle_stop: value(Field::NotifyIdleStop),
        update_check: value(Field::UpdateCheck),
        update_channel: value(Field::UpdateChannel),
        lazy_start: value(Field::LazyStart),
        engine_at_login: value(Field::EngineAtLogin),
        keep_running: value(Field::KeepRunning),
        idle_timeout: value(Field::IdleTimeout),
        start_timeout: value(Field::StartTimeout),
        transport: value(Field::Transport),
        memory_max: value(Field::MemoryMax),
        memory_high: value(Field::MemoryHigh),
        swap_max: value(Field::SwapMax),
        cpus: value(Field::Cpus),
        reclaim: value(Field::Reclaim),
        manage_context: value(Field::ManageContext),
        default_pipe: value(Field::DefaultPipe),
        host_internal: value(Field::HostInternal),
        file_events: value(Field::FileEvents),
        firewall_backend: value(Field::FirewallBackend),
    };
    let rows = daemon_entries(model, &errors);
    let daemon_note = changes
        .iter()
        .find(|change| change.field == Field::Daemon && !change.keys.is_empty())
        .map(|change| {
            let outcome = verdict::outcome(change.apply, model.engine());
            format!("{}: {}", outcome.note(), change.keys.join(", "))
        })
        .unwrap_or_default();
    let summary = model.summary();
    View {
        form,
        rows,
        daemon_error: errors.daemon.table.clone().unwrap_or_default(),
        daemon_note,
        daemon_preview: daemon::preview(&config.docker.daemon),
        apply: ApplyState {
            dirty: summary.dirty,
            summary: summary.summary.into(),
            detail: summary.detail.into(),
            error: summary.error.into(),
            can_apply: summary.can_apply,
            busy: summary.busy,
        },
        restart: restart_notice(model.last_verdict(), model.restart_pending()),
    }
}

fn daemon_entries(model: &SettingsModel, errors: &FormErrors) -> Vec<EditableEntry> {
    model
        .daemon_rows()
        .iter()
        .enumerate()
        .map(|(index, row)| EditableEntry {
            key: row.key.as_str().into(),
            value: row.value.as_str().into(),
            error: errors.daemon.row(index).unwrap_or_default().into(),
        })
        .collect()
}

pub fn memory_default(effective: Option<u64>) -> String {
    match effective {
        Some(bytes) => format!("half the VM's memory, now {}", ByteSize(bytes)),
        None => format!("half the VM's memory, at least {DEFAULT_MEMORY_MAX_MIN}"),
    }
}

fn tone(tone: Tone) -> StatusTone {
    match tone {
        Tone::Neutral => StatusTone::Neutral,
        Tone::Success => StatusTone::Success,
        Tone::Warning => StatusTone::Warning,
        Tone::Danger => StatusTone::Danger,
    }
}

fn render(app: &AppWindow, store: &SettingsStore) {
    let view = view(&store.model.borrow());
    let data = app.global::<SettingsData>();
    data.set_form(view.form);
    data.set_daemon_error(view.daemon_error.into());
    data.set_daemon_note(view.daemon_note.into());
    data.set_daemon_preview(view.daemon_preview.into());
    data.set_apply_state(view.apply);
    data.set_restart(view.restart);
    data.set_memory_default(memory_default(*store.effective_memory.borrow()).into());
    store.sync_rows(view.rows);
}

fn render_startup(app: &AppWindow, store: &SettingsStore) {
    let Some(probe) = &store.startup else {
        return;
    };
    let view = probe.read(store.model.borrow().saved().general.start_at_login);
    app.global::<SettingsData>().set_startup(StartupState {
        label: view.label.into(),
        hint: view.hint.into(),
        tone: tone(view.tone),
    });
}

fn update(app: &AppWindow, change: impl FnOnce(&mut SettingsModel) -> bool) {
    with(app, |store| {
        if change(&mut store.model.borrow_mut()) {
            render(app, store);
        }
    });
}

fn submit(
    app: &AppWindow,
    requests: &Requests,
    build: impl FnOnce(&mut SettingsModel) -> Option<ConfigChange>,
) {
    let change = with(app, |store| {
        let change = build(&mut store.model.borrow_mut());
        render(app, store);
        change
    })
    .flatten();
    if let Some(change) = change {
        requests(Request::Settings(SettingsRequest::Apply(Box::new(change))));
    }
}

pub fn bind(app: &AppWindow, config: &Config, requests: &Requests, startup: Option<StartupProbe>) {
    let store = Rc::new(SettingsStore {
        model: RefCell::new(SettingsModel::new(config.clone())),
        startup,
        effective_memory: RefCell::new(None),
        rows: RefCell::default(),
        notify: ModelNotify::default(),
    });
    let data = app.global::<SettingsData>();
    let policy = wisp_core::policy::current();
    data.set_telemetry_managed(policy.disable_telemetry);
    data.set_default_pipe_managed(policy.disable_default_pipe);
    data.set_update_check_managed(policy.disable_update_checks);
    data.set_dedicated_vm_required(policy.require_dedicated_vm);
    data.set_daemon_entries(ModelRc::from(store.clone()));
    data.set_daemon_owned(ModelRc::from(Rc::new(VecModel::from(
        daemon::owned_rows()
            .into_iter()
            .map(|row| LockedEntry {
                key: row.key.into(),
                value: row.value.into(),
                reason: row.reason.into(),
            })
            .collect::<Vec<_>>(),
    ))));
    data.set_startup(StartupState {
        label: startup::StartupView::unknown().label.into(),
        hint: "".into(),
        tone: StatusTone::Neutral,
    });
    render(app, &store);
    render_startup(app, &store);

    let weak = app.as_weak();
    data.on_toggled(move |key, value| {
        if let Some(app) = weak.upgrade() {
            update(&app, |model| model.edit(Edit::Toggle(field(key), value)));
        }
    });
    let weak = app.as_weak();
    data.on_edited(move |key, value| {
        if let Some(app) = weak.upgrade() {
            update(&app, |model| {
                model.edit(Edit::Text(field(key), value.into()))
            });
        }
    });
    let weak = app.as_weak();
    data.on_chosen(move |key, index| {
        if let Some(app) = weak.upgrade() {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            update(&app, |model| model.edit(Edit::Choice(field(key), index)));
        }
    });
    let weak = app.as_weak();
    data.on_daemon_key_edited(move |index, key| {
        if let (Some(app), Ok(index)) = (weak.upgrade(), usize::try_from(index)) {
            update(&app, |model| model.edit_daemon_key(index, key.into()));
        }
    });
    let weak = app.as_weak();
    data.on_daemon_value_edited(move |index, value| {
        if let (Some(app), Ok(index)) = (weak.upgrade(), usize::try_from(index)) {
            update(&app, |model| model.edit_daemon_value(index, value.into()));
        }
    });
    let weak = app.as_weak();
    data.on_daemon_removed(move |index| {
        if let (Some(app), Ok(index)) = (weak.upgrade(), usize::try_from(index)) {
            update(&app, |model| model.remove_daemon_row(index));
        }
    });
    let weak = app.as_weak();
    data.on_daemon_added(move || {
        if let Some(app) = weak.upgrade() {
            update(&app, |model| {
                model.add_daemon_row();
                true
            });
        }
    });
    let weak = app.as_weak();
    data.on_discard(move || {
        if let Some(app) = weak.upgrade() {
            update(&app, |model| {
                model.discard();
                true
            });
        }
    });
    let weak = app.as_weak();
    let send = requests.clone();
    data.on_apply(move || {
        if let Some(app) = weak.upgrade() {
            submit(&app, &send, SettingsModel::apply);
        }
    });
    let weak = app.as_weak();
    let send = requests.clone();
    data.on_reset_defaults(move || {
        if let Some(app) = weak.upgrade() {
            submit(&app, &send, SettingsModel::reset);
        }
    });
    let send = requests.clone();
    data.on_restart_engine(move || send(Request::Settings(SettingsRequest::RestartEngine)));
}

fn show_config(app: &AppWindow, config: &Config) {
    app.invoke_apply_theme(theme_preference(config.ui.theme));
    dashboard::apply_config(app, config);
}

/// A config read from wispd, or written by the Troubleshoot page's reset.
pub fn apply_config(app: &AppWindow, config: &Config) {
    show_config(app, config);
    with(app, |store| {
        store.model.borrow_mut().load(config.clone());
        render(app, store);
        render_startup(app, store);
    });
}

fn toast(app: &AppWindow, tone: StatusTone, title: &str, message: &str) {
    app.invoke_show_toast(ToastData {
        tone,
        title: title.into(),
        message: message.into(),
        action: ToastAction::None,
    });
}

pub fn applied(app: &AppWindow, config: &Config) {
    show_config(app, config);
    let verdict = with(app, |store| {
        let verdict = store.model.borrow_mut().applied(config.clone());
        render(app, store);
        render_startup(app, store);
        verdict
    });
    let message = verdict
        .map(|verdict| verdict.lines().join("\n"))
        .filter(|lines| !lines.is_empty())
        .unwrap_or_else(|| "Everything is in effect.".to_owned());
    toast(app, StatusTone::Success, "Settings applied", &message);
    let weak = app.as_weak();
    Timer::single_shot(STARTUP_RECHECK, move || {
        if let Some(app) = weak.upgrade() {
            refresh_startup(&app);
        }
    });
}

pub fn rejected(app: &AppWindow, message: String) {
    update(app, |model| {
        model.rejected(message);
        true
    });
}

pub fn engine_active(app: &AppWindow, active: bool) {
    with(app, |store| {
        let was = store.model.borrow().engine();
        store.model.borrow_mut().engine_active(active);
        if store.model.borrow().engine() != was {
            render(app, store);
        }
    });
}

/// The engine's memory limit from `get_stats`; it is the default only while none is set.
pub fn effective_memory(app: &AppWindow, bytes: Option<u64>) {
    with(app, |store| {
        if store.model.borrow().saved().resources.memory_max.is_some() {
            return;
        }
        if store.effective_memory.replace(bytes) != bytes {
            render(app, store);
        }
    });
}

pub fn refresh_startup(app: &AppWindow) {
    with(app, |store| render_startup(app, store));
}

pub fn model_snapshot(app: &AppWindow) -> Option<SettingsModel> {
    with(app, |store| store.model.borrow().clone())
}
