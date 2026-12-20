use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tracing::warn;

use crate::{
    services::{
        browser,
        docker::{ContainerOp, PruneScope, Request, Target},
    },
    state::{
        actions::{self, count, stats},
        compose, networks, reference,
        resources::{
            Change, Filter, ImageEntry, Nav, Resource, ResourceList, ResourceView, Sort,
            query::Column,
        },
        run_form::{self, RunForm},
        volumes,
    },
    ui::{self, AppWindow, ListKey, ResourceKind},
};

/// Hands a request to the action service on the services thread.
pub type Requests = Rc<dyn Fn(Request)>;

/// Runs `f` on the resource models bound to the window.
pub fn view<R>(app: &AppWindow, f: impl FnOnce(ResourceView<'_>) -> R) -> Option<R> {
    let (containers, images, volumes, networks, projects) = (
        app.get_containers(),
        app.get_images(),
        app.get_volumes(),
        app.get_networks(),
        app.get_compose_projects(),
    );
    let view = ResourceView {
        containers: containers.as_any().downcast_ref()?,
        images: images.as_any().downcast_ref()?,
        volumes: volumes.as_any().downcast_ref()?,
        networks: networks.as_any().downcast_ref()?,
        projects: projects.as_any().downcast_ref()?,
    };
    Some(f(view))
}

pub fn sort_state<C: Column>(sort: Sort<C>) -> ui::SortState {
    ui::SortState {
        column: count(sort.column.index()),
        ascending: sort.ascending,
    }
}

fn filter(filter: &ui::ListFilter) -> Filter {
    Filter {
        search: filter.search.to_string(),
        show_all: filter.show_all,
        grouped: filter.grouped,
    }
}

pub(super) fn sync_container_selection(app: &AppWindow, view: &ResourceView<'_>) {
    let mut selected = view.containers.selected_items();
    let run = app.global::<ui::ComposeState>().get_run();
    let mut selection = actions::container_selection(&selected);
    if run.phase == ui::ProcessPhase::Running {
        selected.retain(|container| !compose::busy(&run, container));
        if count(selected.len()) != selection.count {
            // The selection stays intact. Only the commands that can run change.
            selection = ui::ContainerSelection {
                count: selection.count,
                names: selection.names,
                ..actions::container_selection(&selected)
            };
        }
    }
    app.set_container_selection(selection);
}

/// Pushes what the toolbars, dialogs and headers show: selection, enablement, counts and sort.
pub fn sync(app: &AppWindow, view: &ResourceView<'_>) {
    let containers = view.containers;
    let images = view.images;
    sync_container_selection(app, view);
    app.set_container_sort(sort_state(containers.sort()));
    app.set_container_stats(stats(
        "container",
        containers.len(),
        containers.row_count(),
        containers.count_where(|c| c.state.is_running()),
        "running",
    ));
    let all_images = images.items();
    app.set_image_selection(actions::image_selection(&images.selected_items()));
    app.set_image_sort(sort_state(images.sort()));
    app.set_image_stats(stats(
        "image",
        all_images.len(),
        images.row_count(),
        all_images.iter().filter(|i| i.containers > 0).count(),
        "in use",
    ));
    app.set_prune_estimate(actions::prune_estimate(&all_images));
    volumes::sync(app, view);
    networks::sync(app, view);
    compose::sync(app, view);
}

fn nav(key: ListKey) -> Option<Nav> {
    Some(match key {
        ListKey::Up => Nav::Up,
        ListKey::Down => Nav::Down,
        ListKey::PageUp => Nav::PageUp,
        ListKey::PageDown => Nav::PageDown,
        ListKey::Home => Nav::Home,
        ListKey::End => Nav::End,
        _ => return None,
    })
}

fn on_key<T: Resource>(list: &ResourceList<T>, key: ListKey, shift: bool) -> i32 {
    if let Some(nav) = nav(key) {
        return list.navigate(nav, shift).map_or(-1, count);
    }
    match key {
        ListKey::SelectAll => list.select_all(),
        ListKey::Clear => list.clear_selection(),
        ListKey::Activate => {
            list.activate();
        }
        _ => {}
    }
    list.cursor_row().map_or(-1, count)
}

fn with_list<R>(view: &ResourceView<'_>, kind: ResourceKind, on: impl ListAction<R>) -> R {
    match kind {
        ResourceKind::Containers => on.run(view.containers),
        ResourceKind::Images => on.run(view.images),
        ResourceKind::Volumes => on.run(view.volumes),
        ResourceKind::Networks => on.run(view.networks),
        ResourceKind::Compose => on.run(view.projects),
    }
}

trait ListAction<R> {
    fn run<T: Resource>(self, list: &ResourceList<T>) -> R;
}

struct Click(usize, bool, bool);

impl ListAction<()> for Click {
    fn run<T: Resource>(self, list: &ResourceList<T>) {
        list.click(self.0, self.1, self.2);
    }
}

struct Key(ListKey, bool);

impl ListAction<i32> for Key {
    fn run<T: Resource>(self, list: &ResourceList<T>) -> i32 {
        on_key(list, self.0, self.1)
    }
}

struct SetFilter(Filter);

impl ListAction<()> for SetFilter {
    fn run<T: Resource>(self, list: &ResourceList<T>) {
        list.set_filter(&self.0);
    }
}

struct SortBy(usize);

impl ListAction<()> for SortBy {
    fn run<T: Resource>(self, list: &ResourceList<T>) {
        list.sort_by(self.0);
    }
}

/// Runs a list callback and re-syncs the toolbars afterwards.
fn on_list<R: Default>(
    app: &slint::Weak<AppWindow>,
    kind: ResourceKind,
    action: impl ListAction<R>,
) -> R {
    let Some(app) = app.upgrade() else {
        return R::default();
    };
    view(&app, |view| {
        let result = with_list(&view, kind, action);
        sync(&app, &view);
        result
    })
    .unwrap_or_default()
}

/// A click on a column header of a page whose sort lives in a page global.
pub fn sort_list(app: &slint::Weak<AppWindow>, kind: ResourceKind, column: i32) {
    if let Ok(column) = usize::try_from(column) {
        on_list(app, kind, SortBy(column));
    }
}

pub fn bind_lists(app: &AppWindow, docker_pipe: String) {
    let weak = app.as_weak();
    app.on_resource_clicked(move |kind, row, ctrl, shift| {
        if let Ok(row) = usize::try_from(row) {
            on_list(&weak, kind, Click(row, ctrl, shift));
        }
    });
    let weak = app.as_weak();
    app.on_resource_key(move |kind, key, shift| on_list(&weak, kind, Key(key, shift)));
    let weak = app.as_weak();
    app.on_resource_filter_changed(move |kind, value| {
        on_list(&weak, kind, SetFilter(filter(&value)));
    });
    let weak = app.as_weak();
    app.on_resource_sort_requested(move |kind, column| {
        if let Ok(column) = usize::try_from(column) {
            on_list(&weak, kind, SortBy(column));
        }
    });
    app.on_open_link(|url| {
        if let Err(error) = browser::open(&url) {
            warn!(error = %error, "cannot open a port link");
        }
    });
    app.on_check_tag(|text| match reference::parse_tag_target(&text) {
        Ok(_) => "".into(),
        Err(error) => error.to_string().into(),
    });
    app.on_preview_run(move |form| {
        let form = run_form(&form);
        match run_form::parse(&form) {
            Ok(spec) => ui::RunPreview {
                command: run_form::command(&spec, &docker_pipe).into(),
                error: "".into(),
            },
            Err(error) => ui::RunPreview {
                command: "".into(),
                error: error.to_string().into(),
            },
        }
    });
}

fn restart(choice: ui::RestartChoice) -> crate::services::docker::control::RestartPolicy {
    use crate::services::docker::control::RestartPolicy;
    match choice {
        ui::RestartChoice::No => RestartPolicy::No,
        ui::RestartChoice::Always => RestartPolicy::Always,
        ui::RestartChoice::UnlessStopped => RestartPolicy::UnlessStopped,
        ui::RestartChoice::OnFailure => RestartPolicy::OnFailure,
    }
}

fn run_form(form: &ui::RunForm) -> RunForm {
    RunForm {
        image: form.image.to_string(),
        name: form.name.to_string(),
        ports: form.ports.to_string(),
        env: form.env.to_string(),
        volumes: form.volumes.to_string(),
        gpu: form.gpu.to_string(),
        restart: restart(form.restart),
    }
}

pub fn container_op(op: ui::ContainerOp) -> ContainerOp {
    match op {
        ui::ContainerOp::Start => ContainerOp::Start,
        ui::ContainerOp::Stop => ContainerOp::Stop,
        ui::ContainerOp::Restart => ContainerOp::Restart,
        ui::ContainerOp::Pause => ContainerOp::Pause,
        ui::ContainerOp::Unpause => ContainerOp::Unpause,
    }
}

fn selected_images(app: &slint::Weak<AppWindow>) -> Vec<ImageEntry> {
    app.upgrade()
        .and_then(|app| view(&app, |view| view.images.selected_items()))
        .unwrap_or_default()
}

fn send_containers(app: &slint::Weak<AppWindow>, requests: &Requests, op: ContainerOp) {
    let Some(app) = app.upgrade() else {
        return;
    };
    let selected = view(&app, |view| view.containers.selected_items()).unwrap_or_default();
    request_containers(&app, requests, op, actions::targets(op, &selected));
}

/// Marks pending actions until dockerd answers. Returns whether a request was sent.
pub fn request_containers(
    app: &AppWindow,
    requests: &Requests,
    op: ContainerOp,
    mut targets: Vec<Target>,
) -> bool {
    // The dashboard and detail view also come through here. Recheck the latest
    // state, including project commands that can continue with their dialog hidden.
    let run = app.global::<ui::ComposeState>().get_run();
    let mut skipped = false;
    let bound = view(app, |view| {
        targets.retain(|target| {
            view.containers.get(&target.id).is_some_and(|container| {
                if compose::busy(&run, &container) {
                    skipped = true;
                    return false;
                }
                actions::op_applies(op, &container)
            })
        });
    });
    if skipped {
        compose::report_busy(app, &run, targets.is_empty());
    }
    if bound.is_none() || targets.is_empty() {
        return false;
    }
    let generation = app.get_container_action_generation().wrapping_add(1);
    app.set_container_action_generation(generation);
    super::store::apply_resources(
        app,
        vec![Change::Transition {
            ids: targets.iter().map(|target| target.id.clone()).collect(),
            generation,
            op: Some(op),
        }],
    );
    requests(Request::Containers {
        generation,
        op,
        targets,
    });
    true
}

pub fn bind_actions(app: &AppWindow, requests: &Requests) {
    super::image_report::bind(app);
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_container_action(move |op| {
        send_containers(&weak, &send, container_op(op));
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_remove_containers(move |volumes| {
        send_containers(&weak, &send, ContainerOp::Remove { volumes });
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_remove_images(move |force| {
        let references: Vec<String> = selected_images(&weak)
            .iter()
            .map(|image| image.reference().to_owned())
            .collect();
        if !references.is_empty() {
            send(Request::RemoveImages { references, force });
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_tag_image(move |target| {
        let Ok(target) = reference::parse_tag_target(&target) else {
            return;
        };
        if let [image] = selected_images(&weak).as_slice() {
            send(Request::TagImage {
                source: image.id.clone(),
                tag: target.tag_or_latest().to_owned(),
                repository: target.repository,
            });
        }
    });
    let send = requests.clone();
    app.on_prune_images(move |scope| {
        send(Request::PruneImages(match scope {
            ui::PruneScope::Dangling => PruneScope::Dangling,
            ui::PruneScope::Unused => PruneScope::Unused,
        }));
    });
    let send = requests.clone();
    app.on_run_image(move |form| {
        if let Ok(spec) = run_form::parse(&run_form(&form)) {
            send(Request::Run(Box::new(spec)));
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_inspect_image(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let Some((image, users)) = view(&app, |view| {
            let image = view
                .images
                .cursor_item()
                .or_else(|| view.images.selected_items().into_iter().next())?;
            let users: Vec<ui::KeyValue> = view
                .containers
                .items()
                .into_iter()
                .filter(|c| c.image_id == image.id)
                .map(|c| ui::KeyValue {
                    key: c.name.into(),
                    value: c.state.label().into(),
                })
                .collect();
            Some((image, users))
        })
        .flatten() else {
            return;
        };
        app.global::<ui::ImageReportState>().invoke_close();
        let generation = app.get_image_detail().generation.wrapping_add(1);
        app.set_image_detail(ui::ImageDetail {
            generation,
            reference: image.reference().into(),
            id: image.id.as_str().into(),
            loading: true,
            error: "".into(),
            layers: ModelRc::default(),
            labels: ModelRc::default(),
            analysis: ModelRc::default(),
            containers: ModelRc::from(Rc::new(VecModel::from(users))),
        });
        send(Request::InspectImage(image.id.to_string(), generation));
    });
}
