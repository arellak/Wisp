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
    },
    ui::{AppWindow, KeyValue, StatusTone, ThemePreference, ToastData},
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
    render(app, &Connection::Connecting, context);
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
