//! The dashboard (#47): engine state, resource charts from wispd's `metrics` topic, disk,
//! counts, running containers and recent events.

pub mod activity;
pub mod counts;
pub mod metrics;
pub mod running;
#[cfg(windows)]
pub(crate) mod wsl;

use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tracing::warn;
use wisp_core::{Config, duration, resources::OomEvent};
use wisp_ipc::EngineVersions;

use crate::{
    services::{
        MetricsUpdate, browser,
        docker::{ContainerOp, Request, Target},
    },
    state::{
        bindings::{self, Requests},
        resources::{Change, ResourceView, format::unix_now},
    },
    ui::{AppWindow, DashboardData, EnginePhase, EngineStatus, KeyValue, StatusTone},
};
use activity::{ActivityModel, container_event};
use counts::Counts;
use metrics::{MetricsModel, POINTS, disk_summary};

const DOCKER: &str = "Docker";
const AGENT: &str = "Agent";

/// What the dashboard says while the engine is stopped (ADR-012's idle shutdown).
pub fn stopped_note(config: &Config) -> String {
    let start = if config.engine.lazy_start {
        "Stopped to save memory. It starts automatically on the first docker command."
    } else {
        "The engine is stopped and uses no memory. Start it to run containers."
    };
    if config.engine.idle_shutdown_enabled() {
        format!(
            "{start} Wisp stops it again {} after the last container exits.",
            duration::format(config.engine.idle_timeout),
        )
    } else {
        start.to_owned()
    }
}

pub fn bind(app: &AppWindow, config: &Config, requests: &Requests) {
    #[cfg(windows)]
    wsl::bind(app);
    let data = app.global::<DashboardData>();
    data.set_points(i32::try_from(POINTS).unwrap_or(i32::MAX));
    data.set_tiles(ModelRc::from(Rc::new(MetricsModel::default())));
    data.set_activity(ModelRc::from(Rc::new(ActivityModel::default())));
    data.set_disk(disk_summary(None, false));
    data.set_stopped_note(stopped_note(config).into());

    let weak = app.as_weak();
    let send = requests.clone();
    data.on_stop_container(move |id| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let target = bindings::view(&app, |view| view.containers.get(&id)).flatten();
        if let Some(container) = target {
            send(Request::Containers {
                op: ContainerOp::Stop,
                targets: vec![Target {
                    id: container.id,
                    name: container.name,
                }],
            });
        }
    });
    let weak = app.as_weak();
    let send = requests.clone();
    data.on_stop_project(move |project| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let targets = bindings::view(&app, |view| {
            running::project_targets(&view.containers.items(), &project)
        })
        .unwrap_or_default();
        if !targets.is_empty() {
            send(Request::Containers {
                op: ContainerOp::Stop,
                targets,
            });
        }
    });
    let weak = app.as_weak();
    data.on_open_page(move |page| {
        if let Some(app) = weak.upgrade() {
            app.set_page(page);
        }
    });
    data.on_open_link(|url| {
        if let Err(error) = browser::open(&url) {
            warn!(error = %error, "cannot open a port link");
        }
    });
}

fn metrics(app: &AppWindow, f: impl FnOnce(&MetricsModel)) {
    let tiles = app.global::<DashboardData>().get_tiles();
    match tiles.as_any().downcast_ref::<MetricsModel>() {
        Some(model) => f(model),
        None => warn!("the dashboard metrics are not bound"),
    }
}

fn activity(app: &AppWindow, f: impl FnOnce(&ActivityModel)) {
    let events = app.global::<DashboardData>().get_activity();
    match events.as_any().downcast_ref::<ActivityModel>() {
        Some(model) => f(model),
        None => warn!("the dashboard activity is not bound"),
    }
}

pub fn apply_metrics(app: &AppWindow, update: MetricsUpdate) {
    let data = app.global::<DashboardData>();
    let busy = data.get_disk().busy;
    metrics(app, |model| {
        let disk = model.update(|history| {
            match update {
                MetricsUpdate::History(samples) => history.replace(samples),
                MetricsUpdate::Sample(sample) => {
                    history.push(*sample);
                }
            }
            history.disk(busy)
        });
        data.set_disk(disk);
    });
    activity(app, |model| model.refresh(unix_now()));
}

pub fn set_disk_busy(app: &AppWindow, busy: bool) {
    let data = app.global::<DashboardData>();
    let mut disk = data.get_disk();
    disk.busy = busy;
    data.set_disk(disk);
}

/// The running list and the counts follow the Docker resource feed.
pub fn sync(app: &AppWindow, view: &ResourceView<'_>) {
    let data = app.global::<DashboardData>();
    let running = running::running(&view.containers.items());
    data.set_running(running::ui_rows(&running));
    data.set_running_more(running::more_text(running.more).into());
    data.set_counts(ModelRc::from(Rc::new(VecModel::from(
        Counts::of(view).tiles(),
    ))));
}

/// Adds the container state changes in `changes` to the recent events, before they apply.
pub fn note_changes(app: &AppWindow, view: &ResourceView<'_>, changes: &[Change]) {
    let now = unix_now();
    for change in changes {
        let event = match change {
            Change::ContainerState { id, state } => view.containers.get(id).and_then(|before| {
                (before.state != *state)
                    .then(|| container_event(&before.name, *state))
                    .flatten()
            }),
            Change::ContainerRemoved(id) => view
                .containers
                .get(id)
                .map(|before| (format!("{} removed", before.name), StatusTone::Neutral)),
            _ => None,
        };
        if let Some((text, tone)) = event {
            activity(app, |model| model.push(now, text, tone));
        }
    }
}

pub fn engine_event(before: &EngineStatus, after: &EngineStatus) -> Option<(String, StatusTone)> {
    if before.phase == after.phase || after.phase == EnginePhase::Connecting {
        return None;
    }
    let text = match after.phase {
        EnginePhase::Running => "Engine running".to_owned(),
        EnginePhase::Stopped => "Engine stopped".to_owned(),
        EnginePhase::Starting => "Engine starting".to_owned(),
        EnginePhase::Stopping => "Engine stopping".to_owned(),
        EnginePhase::NotInstalled => "Engine not installed".to_owned(),
        EnginePhase::Failed => format!("Engine failed: {}", after.detail),
        EnginePhase::Offline | EnginePhase::Connecting => after.label.to_string(),
    };
    Some((text, after.tone))
}

pub fn note_engine(app: &AppWindow, before: &EngineStatus, after: &EngineStatus) {
    if let Some((text, tone)) = engine_event(before, after) {
        activity(app, |model| model.push(unix_now(), text, tone));
    }
}

pub fn note_oom(app: &AppWindow, oom: &OomEvent) {
    let text = match oom.kills {
        1 => "Out of memory: 1 process killed".to_owned(),
        n => format!("Out of memory: {n} processes killed"),
    };
    activity(app, |model| {
        model.push(unix_now(), text, StatusTone::Danger)
    });
}

pub fn version_rows(versions: Option<&EngineVersions>) -> Vec<KeyValue> {
    let Some(versions) = versions else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    if let Some(dockerd) = &versions.dockerd {
        let text = match &versions.containerd {
            Some(containerd) => format!("{dockerd}, containerd {containerd}"),
            None => dockerd.clone(),
        };
        rows.push(KeyValue {
            key: DOCKER.into(),
            value: text.into(),
        });
    }
    rows.push(KeyValue {
        key: AGENT.into(),
        value: versions.agent.as_str().into(),
    });
    rows
}

/// Adds the engine's versions to the engine details; the next connection update drops them.
pub fn apply_versions(app: &AppWindow, versions: Option<&EngineVersions>) {
    let current = app.get_engine_details();
    let mut rows: Vec<KeyValue> = current
        .iter()
        .filter(|row| row.key != DOCKER && row.key != AGENT)
        .collect();
    rows.extend(version_rows(versions));
    app.set_engine_details(ModelRc::from(Rc::new(VecModel::from(rows))));
}

pub fn apply_config(app: &AppWindow, config: &Config) {
    app.global::<DashboardData>()
        .set_stopped_note(stopped_note(config).into());
}

pub fn coexistence(running: &[String]) -> String {
    if running.is_empty() {
        return String::new();
    }
    format!(
        "Docker Desktop is running ({}). Both engines use memory; quit Docker Desktop while you \
         use Wisp.",
        running.join(", "),
    )
}

pub fn set_coexistence(app: &AppWindow, running: &[String]) {
    app.global::<DashboardData>()
        .set_coexistence(coexistence(running).into());
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn status(phase: EnginePhase, tone: StatusTone, label: &str, detail: &str) -> EngineStatus {
        EngineStatus {
            phase,
            tone,
            label: label.into(),
            detail: detail.into(),
            ..EngineStatus::default()
        }
    }

    #[test]
    fn docker_desktop_gets_a_warning_only_while_it_runs() {
        assert!(coexistence(&[]).is_empty());
        assert!(
            coexistence(&["Docker Desktop.exe".to_owned()])
                .starts_with("Docker Desktop is running (Docker Desktop.exe)."),
        );
    }

    #[test]
    fn the_stopped_note_explains_idle_shutdown() {
        let config = Config::default();
        assert_eq!(
            stopped_note(&config),
            "Stopped to save memory. It starts automatically on the first docker command. Wisp \
             stops it again 5m after the last container exits.",
        );
        let mut manual = Config::default();
        manual.engine.lazy_start = false;
        manual.engine.idle_timeout = Duration::ZERO;
        assert_eq!(
            stopped_note(&manual),
            "The engine is stopped and uses no memory. Start it to run containers.",
        );
    }

    #[test]
    fn engine_transitions_become_events() {
        let connecting = status(
            EnginePhase::Connecting,
            StatusTone::Neutral,
            "Connecting",
            "",
        );
        let running = status(EnginePhase::Running, StatusTone::Success, "Running", "");
        let failed = status(
            EnginePhase::Failed,
            StatusTone::Danger,
            "Failed",
            "dockerd did not answer (engine_start_timeout)",
        );
        assert_eq!(
            engine_event(&connecting, &running),
            Some(("Engine running".to_owned(), StatusTone::Success)),
        );
        assert_eq!(engine_event(&running, &running), None);
        assert_eq!(engine_event(&running, &connecting), None);
        assert_eq!(
            engine_event(&running, &failed).unwrap().0,
            "Engine failed: dockerd did not answer (engine_start_timeout)",
        );
    }

    #[test]
    fn versions_read_like_wisp_status() {
        let rows = version_rows(Some(&EngineVersions {
            transport: None,
            agent: "0.1.0".to_owned(),
            dockerd: Some("29.1.3".to_owned()),
            containerd: Some("v2.2.1".to_owned()),
        }));
        assert_eq!(rows[0].value, "29.1.3, containerd v2.2.1");
        assert_eq!(rows[1].key, "Agent");
        assert!(version_rows(None).is_empty());
    }
}
