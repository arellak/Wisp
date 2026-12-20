use std::{path::PathBuf, rc::Rc};

use slint::{Model, ModelRc, VecModel};
use wisp_core::{
    ByteSize, Config, EngineState,
    config::Theme,
    resources::{OomEvent, OomScope},
};

use crate::{
    services::{SettingsUpdate, Update, docker::ActionUpdate, docker::control::ImageDetail},
    state::{
        Connection, about,
        bindings::{self, Requests},
        compose,
        connection::engine_status,
        dashboard, detail,
        details::{self, Diagnostics},
        logs::{self, LogModel},
        navigation, networks, pull,
        resources::{Change, FeedStatus, Filter, Resources, format},
        settings::{self, startup::StartupProbe},
        troubleshoot, update, volumes,
    },
    ui::{
        self, AppWindow, FeedPhase, KeyValue, ResourceFeed, StatusTone, ThemePreference,
        ToastAction, ToastData,
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreContext {
    pub endpoint: String,
    pub docker_pipe: String,
    pub config_file: PathBuf,
    pub logs_dir: PathBuf,
    /// Where "Save" puts a container's log.
    pub downloads_dir: PathBuf,
    /// Where diagnostics bundles go.
    pub diag_dir: PathBuf,
    /// The folder of wisp-gui.exe, with wispd.exe and the third-party notices; `None` in tests.
    pub install_dir: Option<PathBuf>,
}

impl StoreContext {
    fn diagnostics(&self) -> Diagnostics<'_> {
        Diagnostics {
            endpoint: &self.endpoint,
            config_file: &self.config_file,
            logs_dir: &self.logs_dir,
        }
    }
}

pub fn theme_preference(theme: Theme) -> ThemePreference {
    match theme {
        Theme::System => ThemePreference::System,
        Theme::Light => ThemePreference::Light,
        Theme::Dark => ThemePreference::Dark,
    }
}

#[cfg(windows)]
const WISPD_EXE: &str = "wispd.exe";
#[cfg(not(windows))]
const WISPD_EXE: &str = "wispd";

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

pub fn bind(app: &AppWindow, config: &Config, context: &StoreContext, requests: &Requests) {
    app.set_app_version(wisp_core::VERSION.into());
    app.invoke_apply_theme(theme_preference(config.ui.theme));
    let startup = context
        .install_dir
        .as_ref()
        .and_then(|dir| StartupProbe::for_user(dir.join(WISPD_EXE)));
    settings::bind(app, config, requests, startup);
    about::bind(app, context.install_dir.clone());
    app.set_log_lines(ModelRc::from(Rc::new(LogModel::new(
        logs::DEFAULT_CAPACITY,
    ))));
    dashboard::bind(app, config, requests);
    bind_resources(app, &Resources::default());
    bindings::bind_lists(app, context.docker_pipe.clone());
    bindings::bind_actions(app, requests);
    pull::flow::bind(app, requests);
    volumes::bind(app, requests, context.downloads_dir.clone());
    networks::bind(app, requests);
    compose::bind(app, requests, context.downloads_dir.clone());
    detail::bind(app, requests, context.downloads_dir.clone());
    super::search::bind(app, requests);
    render(app, &Connection::Connecting, context);
}

fn bind_resources(app: &AppWindow, resources: &Resources) {
    app.set_containers(ModelRc::from(resources.containers.clone()));
    app.set_images(ModelRc::from(resources.images.clone()));
    app.set_volumes(ModelRc::from(resources.volumes.clone()));
    app.set_networks(ModelRc::from(resources.networks.clone()));
    app.set_compose_projects(ModelRc::from(resources.projects.clone()));
    let filter = |show_all| ui::ListFilter {
        search: "".into(),
        show_all,
        grouped: false,
    };
    let containers = ui::ListFilter {
        grouped: true,
        ..filter(resources.containers.show_all())
    };
    resources.containers.set_filter(&Filter {
        search: String::new(),
        show_all: containers.show_all,
        grouped: true,
    });
    app.set_container_filter(containers);
    app.set_image_filter(filter(resources.images.show_all()));
    bindings::sync(app, &resources.view());
    dashboard::sync(app, &resources.view());
}

pub fn apply_resources(app: &AppWindow, changes: Vec<Change>) {
    let removed: Vec<String> = changes
        .iter()
        .filter_map(|change| match change {
            Change::ContainerRemoved(id) => Some(id.clone()),
            _ => None,
        })
        .collect();
    let applied = bindings::view(app, |view| {
        dashboard::note_changes(app, &view, &changes);
        view.apply_all(changes);
        bindings::sync(app, &view);
        detail::sync(app, &view, &removed);
        dashboard::sync(app, &view);
    });
    if applied.is_none() {
        tracing::warn!("the resource models are not bound");
    }
}

pub fn feed_row(status: &FeedStatus) -> ResourceFeed {
    let (phase, message) = match status {
        FeedStatus::Idle => (FeedPhase::Idle, ""),
        FeedStatus::Loading => (FeedPhase::Loading, ""),
        FeedStatus::Live => (FeedPhase::Live, ""),
        FeedStatus::Reconnecting(message) => (FeedPhase::Reconnecting, message.as_str()),
    };
    ResourceFeed {
        phase,
        message: message.into(),
    }
}

fn toast(tone: StatusTone, title: &str, message: &str, action: ToastAction) -> ToastData {
    ToastData {
        tone,
        title: title.into(),
        message: message.into(),
        action,
    }
}

/// `docker history` drops the shell prefix of instructions that do not run anything.
fn layer_command(created_by: &str) -> String {
    let command = created_by
        .strip_prefix("/bin/sh -c #(nop) ")
        .unwrap_or(created_by);
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn layer_analysis(sizes: impl Iterator<Item = i64>) -> Vec<KeyValue> {
    let mut count = 0;
    let mut total = 0i64;
    let mut largest = 0;
    for size in sizes.filter(|&size| size > 0) {
        count += 1;
        total = total.saturating_add(size);
        largest = largest.max(size);
    }
    [
        ("Non-empty layers", count.to_string()),
        ("Total reported size", format::size(total)),
        ("Largest layer", format::size(largest)),
    ]
    .into_iter()
    .map(|(key, value)| KeyValue {
        key: key.into(),
        value: value.into(),
    })
    .collect()
}

fn apply_image_detail(app: &AppWindow, reference: &str, detail: Result<ImageDetail, String>) {
    let mut current = app.get_image_detail();
    if current.id != reference {
        return;
    }
    current.loading = false;
    if let Ok(reply) = &detail
        && reply.id != reference
    {
        current.error =
            "The engine returned a different image. Refresh Images and try again.".into();
        app.set_image_detail(current);
        return;
    }
    match detail {
        Ok(detail) => {
            let now = format::unix_now();
            current.analysis = model(layer_analysis(detail.layers.iter().map(|layer| layer.size)));
            current.layers = model(
                detail
                    .layers
                    .iter()
                    .map(|layer| ui::ImageLayerRow {
                        size: format::size(layer.size).into(),
                        created: format::ago(layer.created, now).into(),
                        command: layer_command(&layer.created_by).into(),
                    })
                    .collect(),
            );
            current.labels = model(
                detail
                    .labels
                    .into_iter()
                    .map(|(key, value)| KeyValue {
                        key: key.into(),
                        value: value.into(),
                    })
                    .collect(),
            );
        }
        Err(message) => current.error = message.into(),
    }
    app.set_image_detail(current);
}

fn apply_action(app: &AppWindow, update: ActionUpdate) {
    match update {
        ActionUpdate::EngineRequired => {
            volumes::engine_required(app);
            networks::engine_required(app);
            app.invoke_show_toast(toast(
                StatusTone::Warning,
                "The engine is not running",
                "Start the engine first, then try again.",
                ToastAction::StartEngine,
            ));
        }
        ActionUpdate::Failed { title, message } => app.invoke_show_toast(toast(
            StatusTone::Danger,
            &title,
            &message,
            ToastAction::None,
        )),
        ActionUpdate::Succeeded { title, message } => app.invoke_show_toast(toast(
            StatusTone::Success,
            &title,
            &message,
            ToastAction::None,
        )),
        ActionUpdate::Pull(view) => pull::flow::apply(app, &view),
        ActionUpdate::ImageDetail(id, generation, detail) => {
            // Two inspections of the same ID can finish in either order.
            if app.get_image_detail().generation == generation {
                apply_image_detail(app, &id, detail);
            }
        }
        ActionUpdate::VolumeSizes(sizes) => volumes::apply_sizes(app, sizes),
        ActionUpdate::VolumeDetail(name, detail) => volumes::apply_detail(app, &name, detail),
        ActionUpdate::NetworkDetail(id, detail) => networks::apply_detail(app, &id, detail),
        ActionUpdate::ContainersSettled { generation, ids } => apply_resources(
            app,
            vec![Change::Transition {
                ids,
                generation,
                op: None,
            }],
        ),
    }
}

pub fn apply(app: &AppWindow, context: &StoreContext, update: Update) {
    match update {
        Update::Connection(connection) => render(app, &connection, context),
        Update::ActionFailed { action, message } => app.invoke_show_toast(toast(
            StatusTone::Danger,
            action.failure_title(),
            &message,
            ToastAction::None,
        )),
        Update::Log(line) => {
            let lines = app.get_log_lines();
            if let Some(model) = lines.as_any().downcast_ref::<LogModel>() {
                model.push_batch([logs::format_line(&line)]);
            }
        }
        Update::Feed(status) => app.set_resource_feed(feed_row(&status)),
        Update::Resources(changes) => apply_resources(app, changes),
        Update::Show(request) => navigation::show(app, request),
        Update::Quit => {
            if let Err(error) = slint::quit_event_loop() {
                tracing::warn!(error = %error, "cannot close the app after the tray's quit");
            }
        }
        Update::Action(update) => apply_action(app, update),
        Update::Detail(update) => detail::apply(app, update),
        Update::Compose(update) => compose::apply(app, update),
        Update::Stats(stats) => {
            settings::effective_memory(app, stats.memory_max);
            dashboard::apply_lazy_start(app, stats.lazy_start.as_ref());
        }
        Update::Oom(oom) => {
            dashboard::note_oom(app, &oom);
            app.invoke_show_toast(toast(
                StatusTone::Danger,
                "A container ran out of memory",
                &oom_message(&oom),
                ToastAction::None,
            ));
        }
        Update::Metrics(update) => dashboard::apply_metrics(app, update),
        Update::EngineVersions(versions) => {
            dashboard::apply_versions(app, versions.as_ref());
            about::apply_versions(app, versions.as_ref());
        }
        Update::DiskBusy(busy) => dashboard::set_disk_busy(app, busy),
        Update::Config(config) => settings::apply_config(app, &config),
        Update::Settings(SettingsUpdate::Applied(config)) => settings::applied(app, &config),
        Update::Settings(SettingsUpdate::Rejected(message)) => settings::rejected(app, message),
        Update::Troubleshoot(update) => troubleshoot::apply(app, update),
        Update::UpdateState(state) => update::apply(app, state.as_deref()),
    }
}

fn oom_message(oom: &OomEvent) -> String {
    let processes = if oom.kills == 1 {
        "1 process".to_owned()
    } else {
        format!("{} processes", oom.kills)
    };
    match (oom.scope, oom.memory_max) {
        (OomScope::Engine, Some(bytes)) => format!(
            "The engine stopped {processes} that went over the {} memory limit. Raise \
             resources.memory_max to give containers more memory.",
            ByteSize(bytes),
        ),
        (OomScope::Container, _) => format!(
            "The kernel stopped {processes} at a container's own memory limit. The engine stayed \
             under resources.memory_max.",
        ),
        _ => format!("The engine stopped {processes} that ran out of memory."),
    }
}

fn render(app: &AppWindow, connection: &Connection, context: &StoreContext) {
    let before = app.get_engine();
    let after = engine_status(connection);
    #[cfg(windows)]
    dashboard::wsl::engine_changed(app, connection.engine());
    dashboard::note_engine(app, &before, &after);
    pull::flow::engine_changed(app, &before, &after);
    app.set_engine(after);
    about::apply_connection(app, connection);
    settings::engine_active(
        app,
        matches!(
            connection.engine(),
            Some(EngineState::Running | EngineState::Starting),
        ),
    );
    app.set_engine_details(model(details::engine_details(connection)));
    app.set_diagnostics(model(details::diagnostics(
        connection,
        &context.diagnostics(),
    )));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oom_toasts_name_the_limit() {
        assert_eq!(
            oom_message(&OomEvent {
                kills: 2,
                total: 3,
                memory_max: Some(512 << 20),
                scope: OomScope::Engine,
            }),
            "The engine stopped 2 processes that went over the 512MiB memory limit. Raise \
             resources.memory_max to give containers more memory.",
        );
        assert_eq!(
            oom_message(&OomEvent {
                kills: 1,
                total: 1,
                memory_max: Some(2 << 30),
                scope: OomScope::Container,
            }),
            "The kernel stopped 1 process at a container's own memory limit. The engine stayed \
             under resources.memory_max.",
            "GH-308",
        );
    }

    #[test]
    fn analysis_excludes_missing_and_empty_layer_sizes() {
        let rows = layer_analysis([-1, 0, 100, 25].into_iter());
        assert_eq!(rows[0].value.as_str(), "2");
        assert_eq!(rows[1].value.as_str(), format::size(125));
        assert_eq!(rows[2].value.as_str(), format::size(100));
    }

    #[test]
    fn layer_commands_read_like_docker_history() {
        assert_eq!(
            layer_command("/bin/sh -c #(nop)  CMD [\"nginx\" \"-g\"]"),
            "CMD [\"nginx\" \"-g\"]",
        );
        assert_eq!(
            layer_command("RUN /bin/sh -c apk add  curl # buildkit"),
            "RUN /bin/sh -c apk add curl # buildkit",
        );
    }
}
