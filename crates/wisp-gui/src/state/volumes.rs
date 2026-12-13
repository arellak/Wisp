pub(crate) mod backups;

use std::{path::PathBuf, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{
    services::docker::{Request, VolumePrune, VolumeRequest, objects::VolumeDetail},
    state::{
        actions::{count, names, stats},
        bindings::{self, Requests, view},
        forms,
        object_detail::{self, Section, pairs},
        resources::{Change, Container, ResourceView, Volume, format},
    },
    ui::{self, AppWindow, Choice, ResourceKind, StatusTone, ToastAction, ToastData, VolumeState},
};

/// The prune choices, in the order `PruneChoiceDialog` lists them.
pub const PRUNE_SCOPES: [VolumePrune; 2] = [VolumePrune::Anonymous, VolumePrune::All];

pub fn selection(selected: &[Volume]) -> ui::VolumeSelection {
    ui::VolumeSelection {
        count: count(selected.len()),
        names: names(selected.iter().map(|v| v.name.as_str())).into(),
        name: match selected {
            [one] => one.name.as_str().into(),
            _ => "".into(),
        },
        in_use: count(selected.iter().filter(|v| v.users > 0).count()),
    }
}

fn prune_detail(removed: &[&Volume]) -> String {
    if removed.is_empty() {
        return "Nothing to remove.".to_owned();
    }
    let noun = if removed.len() == 1 {
        "volume"
    } else {
        "volumes"
    };
    let sized: Vec<i64> = removed.iter().filter_map(|v| v.size).collect();
    if sized.is_empty() {
        format!("{} {noun}. Measure sizes to see the space.", removed.len())
    } else {
        let total = format::size(sized.iter().sum());
        let prefix = if sized.len() < removed.len() {
            "at least "
        } else {
            ""
        };
        format!("{} {noun}, {prefix}{total} to reclaim.", removed.len())
    }
}

/// What `docker volume prune` and `docker volume prune --all` would remove.
pub fn prune_choices(volumes: &[Volume]) -> Vec<Choice> {
    PRUNE_SCOPES
        .iter()
        .map(|scope| {
            let removed: Vec<&Volume> = volumes
                .iter()
                .filter(|v| v.users == 0 && (*scope == VolumePrune::All || v.anonymous))
                .collect();
            let label = match scope {
                VolumePrune::Anonymous => "Unused anonymous volumes",
                VolumePrune::All => "All unused volumes, named ones too",
            };
            Choice {
                label: label.into(),
                detail: prune_detail(&removed).into(),
                available: !removed.is_empty(),
            }
        })
        .collect()
}

pub fn sync(app: &AppWindow, view: &ResourceView<'_>) {
    let state = app.global::<VolumeState>();
    let volumes = view.volumes;
    let all = volumes.items();
    state.set_selection(selection(&volumes.selected_items()));
    state.set_sort(bindings::sort_state(volumes.sort()));
    state.set_stats(stats(
        "volume",
        all.len(),
        volumes.row_count(),
        all.iter().filter(|v| v.users > 0).count(),
        "in use",
    ));
    state.set_prune_choices(ModelRc::from(Rc::new(VecModel::from(prune_choices(&all)))));
}

pub fn detail_sections(
    detail: &VolumeDetail,
    volume: Option<&Volume>,
    users: &[Container],
) -> Vec<Section> {
    let mut overview = pairs(&[
        ("Driver", detail.driver.clone()),
        ("Mount point", detail.mountpoint.clone()),
        ("Scope", detail.scope.clone()),
        ("Created", object_detail::when(&detail.created)),
        ("Size", volume.map(Volume::size_label).unwrap_or_default()),
        (
            "Compose project",
            volume
                .map(|v| v.project_name().to_owned())
                .unwrap_or_default(),
        ),
    ]);
    overview.extend(
        detail
            .options
            .iter()
            .map(|(key, value)| (format!("Option {key}"), value.clone())),
    );
    let containers = users
        .iter()
        .map(|c| (c.name.clone(), c.state.label().to_owned()))
        .collect();
    vec![
        Section::new("Overview", overview, ""),
        Section::counted("Containers", containers, "No container uses this volume."),
        Section::counted("Labels", detail.labels.clone(), "No labels."),
        Section::new("Files", Vec::new(), ""),
    ]
}

fn users_of(containers: &[Container], name: &str) -> Vec<Container> {
    containers
        .iter()
        .filter(|c| c.volumes.iter().any(|v| v == name))
        .cloned()
        .collect()
}

pub fn apply_detail(app: &AppWindow, name: &str, result: Result<VolumeDetail, String>) {
    let state = app.global::<VolumeState>();
    let current = state.get_detail();
    if current.key != name {
        return;
    }
    state.set_detail_created(
        result
            .as_ref()
            .map(|detail| detail.created.clone())
            .unwrap_or_default()
            .into(),
    );
    let next = match result {
        Ok(detail) => {
            let sections = view(app, |view| {
                let users = users_of(&view.containers.items(), name);
                detail_sections(&detail, view.volumes.get(name).as_ref(), &users)
            })
            .unwrap_or_default();
            object_detail::ready(current, sections)
        }
        Err(message) => object_detail::failed(current, &message),
    };
    state.set_detail(next);
}

pub fn apply_sizes(app: &AppWindow, result: Result<Vec<(String, i64)>, String>) {
    app.global::<VolumeState>().set_sizing(false);
    match result {
        Ok(sizes) => {
            view(app, |view| {
                view.apply_all([Change::VolumeSizes(sizes)]);
                bindings::sync(app, &view);
            });
        }
        Err(message) => app.invoke_show_toast(ToastData {
            tone: StatusTone::Danger,
            title: "Could not measure the volumes".into(),
            message: message.into(),
            action: ToastAction::None,
        }),
    }
}

/// Undoes what a request started in the UI when the action service refused it.
pub fn engine_required(app: &AppWindow) {
    let state = app.global::<VolumeState>();
    state.set_sizing(false);
    let detail = state.get_detail();
    if detail.loading {
        state.set_detail(object_detail::failed(detail, "The engine is not running."));
    }
}

fn selected(app: &slint::Weak<AppWindow>) -> Vec<Volume> {
    app.upgrade()
        .and_then(|app| view(&app, |view| view.volumes.selected_items()))
        .unwrap_or_default()
}

fn notice(app: &AppWindow, title: String, message: String) {
    app.invoke_show_toast(ToastData {
        tone: StatusTone::Info,
        title: title.into(),
        message: message.into(),
        action: ToastAction::None,
    });
}

fn error_text<T>(result: Result<T, forms::FormError>) -> slint::SharedString {
    match result {
        Ok(_) => "".into(),
        Err(error) => error.to_string().into(),
    }
}

pub fn bind(app: &AppWindow, requests: &Requests, downloads: PathBuf) {
    let state = app.global::<VolumeState>();
    let weak = app.as_weak();
    state.on_sort_requested(move |column| {
        bindings::sort_list(&weak, ResourceKind::Volumes, column);
    });
    state.on_check(|form| error_text(forms::volume_spec(&form.name, &form.driver, &form.labels)));
    state.on_suggest_export(move |volume| {
        forms::default_export_path(&downloads, &volume)
            .display()
            .to_string()
            .into()
    });
    state.on_check_export(|path, replace| error_text(forms::export_path(&path, replace)));
    state.on_check_import(|path, volume| {
        error_text(forms::import_path(&path).and_then(|_| forms::volume_name(&volume)))
    });
    state.on_check_clone(|target| error_text(forms::volume_name(&target)));
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_clone_volume(move |source, target| {
        let Some(app) = weak.upgrade() else { return };
        let Ok(target) = forms::volume_name(&target) else {
            return;
        };
        let detail = app.global::<VolumeState>().get_detail();
        if detail.key != source || detail.loading || !detail.error.is_empty() {
            return;
        }
        if view(&app, |v| v.volumes.get(target).is_some()).unwrap_or(true) {
            notice(
                &app,
                "Choose a new volume name".into(),
                format!("{target} already exists."),
            );
            return;
        }
        notice(
            &app,
            format!("Cloning {source}"),
            format!("Copying files to {target}…"),
        );
        send(Request::Volume(VolumeRequest::Clone {
            source: source.to_string(),
            target: target.to_owned(),
        }));
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_empty_volume(move |name, created| {
        let Some(app) = weak.upgrade() else { return };
        let detail = app.global::<VolumeState>().get_detail();
        if detail.key != name || detail.loading || !detail.error.is_empty() || created.is_empty() {
            return;
        }
        notice(
            &app,
            format!("Emptying {name}"),
            "Deleting the files…".to_owned(),
        );
        send(Request::Volume(VolumeRequest::Empty {
            name: name.to_string(),
            created: created.to_string(),
        }));
    });
    let send = requests.clone();
    state.on_create(move |form| {
        if let Ok(spec) = forms::volume_spec(&form.name, &form.driver, &form.labels) {
            send(Request::Volume(VolumeRequest::Create(spec)));
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_remove(move || {
        let names: Vec<String> = selected(&weak).into_iter().map(|v| v.name).collect();
        if !names.is_empty() {
            send(Request::Volume(VolumeRequest::Remove(names)));
        }
    });
    let send = requests.clone();
    state.on_prune(move |choice| {
        if let Some(scope) = usize::try_from(choice)
            .ok()
            .and_then(|i| PRUNE_SCOPES.get(i))
        {
            send(Request::Volume(VolumeRequest::Prune(*scope)));
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_compute_sizes(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<VolumeState>().set_sizing(true);
        }
        send(Request::Volume(VolumeRequest::Sizes));
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_inspect(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let Some(volume) = view(&app, |view| {
            view.volumes
                .cursor_item()
                .or_else(|| view.volumes.selected_items().into_iter().next())
        })
        .flatten() else {
            return;
        };
        let state = app.global::<VolumeState>();
        state.set_detail_created("".into());
        state.set_detail(object_detail::loading(
            &volume.name,
            &volume.name,
            &format!("{} volume", volume.driver),
        ));
        send(Request::Volume(VolumeRequest::Inspect(volume.name)));
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_export(move |path, replace| {
        let (Some(app), Ok(path)) = (weak.upgrade(), forms::export_path(&path, replace)) else {
            return;
        };
        let Ok([volume]) = <[Volume; 1]>::try_from(selected(&weak)) else {
            return;
        };
        notice(
            &app,
            format!("Exporting {}", volume.name),
            "A toast tells when it is done.".to_owned(),
        );
        send(Request::Volume(VolumeRequest::Export {
            name: volume.name,
            path,
            replace,
        }));
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_import(move |path, volume| {
        let (Some(app), Ok(path), Ok(name)) = (
            weak.upgrade(),
            forms::import_path(&path),
            forms::volume_name(&volume),
        ) else {
            return;
        };
        notice(
            &app,
            format!("Importing into {name}"),
            "A toast tells when it is done.".to_owned(),
        );
        send(Request::Volume(VolumeRequest::Import {
            name: name.to_owned(),
            path,
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::resources::ContainerState;

    fn volume(name: &str, users: usize, anonymous: bool, size: Option<i64>) -> Volume {
        Volume {
            name: name.to_owned(),
            driver: "local".to_owned(),
            anonymous,
            users,
            size,
            ..Volume::default()
        }
    }

    #[test]
    fn prune_choices_count_unused_volumes() {
        let volumes = [
            volume("anon", 0, true, Some(1_000_000)),
            volume("named", 0, false, None),
            volume("used", 2, true, Some(5)),
        ];
        let choices = prune_choices(&volumes);
        assert_eq!(choices[0].detail, "1 volume, 1.00MB to reclaim.");
        assert!(choices[0].available);
        assert_eq!(choices[1].detail, "2 volumes, at least 1.00MB to reclaim.");
        let none = prune_choices(&[volume("used", 1, true, None)]);
        assert_eq!(none[1].detail, "Nothing to remove.");
        assert!(!none[1].available);
        let unknown = prune_choices(&[volume("a", 0, true, None)]);
        assert_eq!(
            unknown[0].detail,
            "1 volume. Measure sizes to see the space.",
        );
    }

    #[test]
    fn selection_names_a_single_volume() {
        let one = selection(&[volume("data", 1, false, None)]);
        assert_eq!((one.count, one.name.as_str(), one.in_use), (1, "data", 1));
        let two = selection(&[volume("a", 0, false, None), volume("b", 0, false, None)]);
        assert_eq!((two.name.as_str(), two.names.as_str()), ("", "a and b"));
    }

    #[test]
    fn details_list_users_options_and_labels() {
        let detail = VolumeDetail {
            name: "data".to_owned(),
            driver: "local".to_owned(),
            mountpoint: "/var/lib/docker/volumes/data/_data".to_owned(),
            scope: "local".to_owned(),
            created: "not a time".to_owned(),
            labels: vec![("team".to_owned(), "web".to_owned())],
            options: vec![("type".to_owned(), "tmpfs".to_owned())],
        };
        let user = Container {
            id: "c1".to_owned(),
            name: "web".to_owned(),
            image: "nginx".to_owned(),
            image_id: String::new(),
            state: ContainerState::Running,
            oom_killed: false,
            status: String::new(),
            created: 0,
            ports: Vec::new(),
            compose: None,
            volumes: vec!["data".to_owned()],
            transition: None,
        };
        let users = users_of(std::slice::from_ref(&user), "data");
        let sections = detail_sections(
            &detail,
            Some(&volume("data", 1, false, Some(2_000))),
            &users,
        );
        let titles: Vec<&str> = sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Overview", "Containers (1)", "Labels (1)", "Files"],
        );
        assert!(
            sections[0]
                .items
                .contains(&("Size".to_owned(), "2.00kB".to_owned())),
        );
        assert!(
            sections[0]
                .items
                .contains(&("Option type".to_owned(), "tmpfs".to_owned())),
        );
        assert!(
            sections[0]
                .items
                .contains(&("Created".to_owned(), "not a time".to_owned())),
        );
        assert_eq!(
            sections[1].items,
            [("web".to_owned(), "Running".to_owned())],
        );
        assert!(users_of(&[user], "other").is_empty());
    }
}
