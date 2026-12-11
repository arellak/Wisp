use std::{path::PathBuf, rc::Rc};

use slint::{Model, ModelRc, VecModel};
use wisp_core::{Config, config::Theme};

use crate::{
    services::Update,
    state::{
        Connection,
        connection::engine_status,
        details::{self, Diagnostics},
        logs::{self, LogModel},
        navigation,
        resources::{Change, FeedStatus, ResourceView, Resources},
    },
    ui::{
        AppWindow, FeedPhase, KeyValue, ResourceFeed, ResourceKind, StatusTone, ThemePreference,
        ToastData,
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreContext {
    pub endpoint: String,
    pub config_file: PathBuf,
    pub logs_dir: PathBuf,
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

fn model(items: Vec<KeyValue>) -> ModelRc<KeyValue> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

pub fn bind(app: &AppWindow, config: &Config, context: &StoreContext) {
    app.set_app_version(wisp_core::VERSION.into());
    app.invoke_apply_theme(theme_preference(config.ui.theme));
    app.set_about(model(details::about()));
    app.set_settings(model(details::settings(config)));
    app.set_log_lines(ModelRc::from(Rc::new(LogModel::new(
        logs::DEFAULT_CAPACITY,
    ))));
    bind_resources(app, Resources::default());
    render(app, &Connection::Connecting, context);
}

fn bind_resources(app: &AppWindow, resources: Resources) {
    app.set_containers(ModelRc::from(resources.containers.clone()));
    app.set_images(ModelRc::from(resources.images.clone()));
    app.set_volumes(ModelRc::from(resources.volumes.clone()));
    app.set_networks(ModelRc::from(resources.networks.clone()));
    app.set_compose_projects(ModelRc::from(resources.projects.clone()));
    app.on_resource_clicked(move |kind, row, ctrl, shift| {
        let Ok(row) = usize::try_from(row) else {
            return;
        };
        match kind {
            ResourceKind::Containers => resources.containers.click(row, ctrl, shift),
            ResourceKind::Images => resources.images.click(row, ctrl, shift),
            ResourceKind::Volumes => resources.volumes.click(row, ctrl, shift),
            ResourceKind::Networks => resources.networks.click(row, ctrl, shift),
            ResourceKind::Compose => resources.projects.click(row, ctrl, shift),
        }
    });
}

fn apply_resources(app: &AppWindow, changes: Vec<Change>) {
    let (containers, images, volumes, networks, projects) = (
        app.get_containers(),
        app.get_images(),
        app.get_volumes(),
        app.get_networks(),
        app.get_compose_projects(),
    );
    let view = (|| {
        Some(ResourceView {
            containers: containers.as_any().downcast_ref()?,
            images: images.as_any().downcast_ref()?,
            volumes: volumes.as_any().downcast_ref()?,
            networks: networks.as_any().downcast_ref()?,
            projects: projects.as_any().downcast_ref()?,
        })
    })();
    match view {
        Some(view) => view.apply_all(changes),
        None => tracing::warn!("the resource models are not bound"),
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

pub fn apply(app: &AppWindow, context: &StoreContext, update: Update) {
    match update {
        Update::Connection(connection) => render(app, &connection, context),
        Update::ActionFailed { action, message } => app.invoke_show_toast(ToastData {
            tone: StatusTone::Danger,
            title: action.failure_title().into(),
            message: message.into(),
        }),
        Update::Log(line) => {
            let lines = app.get_log_lines();
            if let Some(model) = lines.as_any().downcast_ref::<LogModel>() {
                model.push_batch([logs::format_line(&line)]);
            }
        }
        Update::Feed(status) => app.set_resource_feed(feed_row(&status)),
        Update::Resources(changes) => apply_resources(app, changes),
        Update::Show(request) => navigation::show(app, request),
    }
}

fn render(app: &AppWindow, connection: &Connection, context: &StoreContext) {
    app.set_engine(engine_status(connection));
    app.set_engine_details(model(details::engine_details(connection)));
    app.set_diagnostics(model(details::diagnostics(
        connection,
        &context.diagnostics(),
    )));
}
