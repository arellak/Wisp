use std::{future::Future, pin::Pin, time::Duration};

use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{mpsc::UnboundedReceiver, oneshot, watch},
    time::Instant,
};
use tracing::{info, warn};

use super::{
    api::ApiError,
    control::{ContainerOp, DockerControl, ImageDetail, PruneScope, RunSpec},
    detail_service::DetailCommand,
    feed::deadline,
    object_actions::{self, NetworkRequest, VolumeRequest},
    objects::{DockerObjects, NetworkDetail, VolumeDetail},
};
use crate::{
    services::{SettingsRequest, Sink, Update, compose::ComposeCommand},
    state::{
        pull::{PullProgress, PullView},
        resources::format::{short_id, size},
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Containers {
        op: ContainerOp,
        targets: Vec<Target>,
    },
    RemoveImages {
        references: Vec<String>,
        force: bool,
    },
    TagImage {
        source: String,
        repository: String,
        tag: String,
    },
    PruneImages(PruneScope),
    Pull(String),
    CancelPull,
    Run(Box<RunSpec>),
    InspectImage(String),
    Volume(VolumeRequest),
    Network(NetworkRequest),
    /// For the container detail service; routed to it before the action service.
    Detail(DetailCommand),
    /// For the compose service; routed to it before the action service.
    Compose(ComposeCommand),
    /// Opens a terminal with `docker exec` in the container; handled on the UI side.
    OpenTerminal(Target),
    /// For the wispd client; routed to it before the action service.
    Settings(SettingsRequest),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActionUpdate {
    /// A request arrived while wispd did not report the engine running; nothing was sent.
    EngineRequired,
    Failed {
        title: String,
        message: String,
    },
    Succeeded {
        title: String,
        message: String,
    },
    Pull(PullView),
    ImageDetail(String, Result<ImageDetail, String>),
    VolumeSizes(Result<Vec<(String, i64)>, String>),
    VolumeDetail(String, Result<VolumeDetail, String>),
    NetworkDetail(String, Result<NetworkDetail, String>),
}

#[derive(Debug, Clone, Copy)]
pub struct ActionOptions {
    /// Pull progress reaches the UI at most this often.
    pub pull_frame: Duration,
    /// Container actions of one bulk request run this many at a time.
    pub parallel: usize,
}

impl Default for ActionOptions {
    fn default() -> Self {
        Self {
            pull_frame: Duration::from_millis(100),
            parallel: 4,
        }
    }
}

type Task<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

/// Called after a prune removed something, so wispd can trim the engine disk (#40).
pub type AfterPrune = Box<dyn Fn()>;

/// Opens a terminal with a shell in the container; returns the error to show.
pub type OpenTerminal = Box<dyn Fn(&Target) -> Result<(), String>>;

/// What actions do outside the Docker API.
pub struct Hooks {
    pub after_prune: AfterPrune,
    pub open_terminal: OpenTerminal,
}

impl Hooks {
    pub fn none() -> Self {
        Self {
            after_prune: Box::new(|| {}),
            open_terminal: Box::new(|_| Ok(())),
        }
    }
}

/// Runs the actions the user starts in the GUI. Requests only reach the Docker API while wispd
/// reports the engine running: any request on the relay would start a stopped engine (#36), so
/// the GUI answers with [`ActionUpdate::EngineRequired`] and offers to start it instead.
/// Results show up through the events feed; failures go to a toast with Docker's message.
pub async fn run(
    api: impl DockerControl + DockerObjects,
    options: ActionOptions,
    mut requests: UnboundedReceiver<Request>,
    running: watch::Receiver<bool>,
    sink: Sink,
    hooks: Hooks,
) {
    let api = &api;
    let sink = &sink;
    let after_prune = &hooks.after_prune;
    let mut tasks: FuturesUnordered<Task<'_>> = FuturesUnordered::new();
    let mut cancel_pull: Option<oneshot::Sender<()>> = None;
    loop {
        tokio::select! {
            request = requests.recv() => {
                let Some(request) = request else {
                    return;
                };
                if request == Request::CancelPull {
                    if let Some(cancel) = cancel_pull.take() {
                        let _ = cancel.send(());
                    }
                    continue;
                }
                if !*running.borrow() {
                    info!("the engine is not running, not sending a Docker API request");
                    sink(Update::Action(ActionUpdate::EngineRequired));
                    continue;
                }
                match request {
                    Request::OpenTerminal(target) => {
                        if let Err(message) = (hooks.open_terminal)(&target) {
                            warn!(message, "cannot open a terminal");
                            sink(Update::Action(ActionUpdate::Failed {
                                title: format!("Could not open a terminal in {}", target.name),
                                message,
                            }));
                        }
                    }
                    Request::Pull(reference) => {
                        let (cancel, cancelled) = oneshot::channel();
                        cancel_pull = Some(cancel);
                        tasks.push(Box::pin(pull(api, options, reference, cancelled, sink)));
                    }
                    request => tasks.push(Box::pin(execute(api, options, request, sink, after_prune))),
                }
            }
            Some(()) = tasks.next(), if !tasks.is_empty() => {}
        }
    }
}

pub fn error_message(error: &ApiError) -> String {
    match error {
        ApiError::Docker(bollard::errors::Error::DockerResponseServerError { message, .. }) => {
            message.clone()
        }
        ApiError::Docker(bollard::errors::Error::DockerStreamError { error }) => error.clone(),
        other => other.to_string(),
    }
}

fn subject(names: &[&str], noun: &str) -> String {
    match names {
        [one] => (*one).to_owned(),
        many => format!("{} {noun}s", many.len()),
    }
}

/// One toast for a bulk action: the first Docker message, and how many more failed.
pub(super) fn failure(verb: &str, noun: &str, failed: &[(&str, ApiError)]) -> Option<ActionUpdate> {
    let ((_, first), rest) = failed.split_first()?;
    let names: Vec<&str> = failed.iter().map(|(name, _)| *name).collect();
    let mut message = error_message(first);
    if !rest.is_empty() {
        message.push_str(&format!(" ({} more failed)", rest.len()));
    }
    Some(ActionUpdate::Failed {
        title: format!("Could not {verb} {}", subject(&names, noun)),
        message,
    })
}

async fn execute(
    api: &(impl DockerControl + DockerObjects),
    options: ActionOptions,
    request: Request,
    sink: &Sink,
    after_prune: &AfterPrune,
) {
    let update = match request {
        Request::Containers { op, targets } => {
            let results: Vec<(&Target, Result<(), ApiError>)> =
                futures_util::stream::iter(&targets)
                    .map(|target| async move { (target, api.container(&target.id, op).await) })
                    .buffer_unordered(options.parallel.max(1))
                    .collect()
                    .await;
            let failed: Vec<(&str, ApiError)> = results
                .into_iter()
                .filter_map(|(target, result)| result.err().map(|e| (target.name.as_str(), e)))
                .collect();
            failure(op.verb(), "container", &failed)
        }
        Request::RemoveImages { references, force } => {
            let mut failed = Vec::new();
            for reference in &references {
                if let Err(error) = api.remove_image(reference, force).await {
                    let name = if reference.starts_with("sha256:") {
                        short_id(reference)
                    } else {
                        reference
                    };
                    failed.push((name, error));
                }
            }
            failure("remove", "image", &failed)
        }
        Request::TagImage {
            source,
            repository,
            tag,
        } => match api.tag_image(&source, &repository, &tag).await {
            Ok(()) => None,
            Err(error) => Some(ActionUpdate::Failed {
                title: format!("Could not tag {repository}:{tag}"),
                message: error_message(&error),
            }),
        },
        Request::PruneImages(scope) => Some(match api.prune_images(scope).await {
            Ok(report) => {
                if report.deleted > 0 || report.reclaimed > 0 {
                    after_prune();
                }
                let plural = if report.deleted == 1 { "" } else { "s" };
                ActionUpdate::Succeeded {
                    title: format!("Reclaimed {}", size(report.reclaimed)),
                    message: format!("Removed {} image{plural}.", report.deleted),
                }
            }
            Err(error) => ActionUpdate::Failed {
                title: "Could not prune images".to_owned(),
                message: error_message(&error),
            },
        }),
        Request::Run(spec) => Some(match api.run(&spec).await {
            Ok(id) => ActionUpdate::Succeeded {
                title: format!(
                    "Started {}",
                    spec.name.as_deref().unwrap_or_else(|| short_id(&id)),
                ),
                message: format!("From {}", spec.image),
            },
            Err(error) => ActionUpdate::Failed {
                title: format!("Could not run {}", spec.image),
                message: error_message(&error),
            },
        }),
        Request::InspectImage(reference) => {
            let detail = api
                .inspect_image(&reference)
                .await
                .map_err(|error| error_message(&error));
            Some(ActionUpdate::ImageDetail(reference, detail))
        }
        Request::Volume(request) => object_actions::volume(api, request, after_prune).await,
        Request::Network(request) => object_actions::network(api, request).await,
        Request::Pull(_)
        | Request::CancelPull
        | Request::Detail(_)
        | Request::Compose(_)
        | Request::OpenTerminal(_)
        | Request::Settings(_) => None,
    };
    if let Some(update) = update {
        if let ActionUpdate::Failed { title, message } = &update {
            warn!(title, message, "action failed");
        }
        sink(Update::Action(update));
    }
}

async fn pull(
    api: &impl DockerControl,
    options: ActionOptions,
    reference: String,
    mut cancelled: oneshot::Receiver<()>,
    sink: &Sink,
) {
    let mut progress = PullProgress::new(&reference);
    let publish =
        |progress: &PullProgress| sink(Update::Action(ActionUpdate::Pull(progress.view())));
    publish(&progress);
    let mut stream = api.pull(&reference);
    let mut flush_at: Option<Instant> = None;
    loop {
        tokio::select! {
            biased;
            _ = &mut cancelled => {
                progress.cancel();
                break;
            }
            message = stream.next() => match message {
                Some(Ok(message)) => {
                    progress.apply(message);
                    flush_at.get_or_insert_with(|| Instant::now() + options.pull_frame);
                }
                Some(Err(error)) => {
                    progress.fail(error_message(&error));
                    break;
                }
                None => {
                    progress.finish();
                    break;
                }
            },
            () = deadline(flush_at) => {
                flush_at = None;
                publish(&progress);
            }
        }
    }
    drop(stream);
    info!(reference, phase = ?progress.phase(), "pull ended");
    publish(&progress);
}
