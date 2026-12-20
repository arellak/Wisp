use std::{cell::Cell, collections::HashSet, future::Future, pin::Pin, time::Duration};

use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{Semaphore, oneshot, watch},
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
    services::{SettingsRequest, Sink, Update, compose::ComposeCommand, engine_queue},
    state::{
        pull::{PullFailure, PullPhase, PullProgress, PullView},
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
        generation: i32,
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
    /// The engine a waiting pull started cannot run; the message says why.
    EngineFailed(String),
    Run(Box<RunSpec>),
    InspectImage(String, i32),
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
    ImageDetail(String, i32, Result<ImageDetail, String>),
    VolumeSizes(Result<Vec<(String, i64)>, String>),
    VolumeDetail(String, Result<VolumeDetail, String>),
    NetworkDetail(String, Result<NetworkDetail, String>),
    /// The container request for these IDs has ended, whatever its outcome (GH-286).
    ContainersSettled {
        generation: i32,
        ids: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct ActionOptions {
    /// Pull progress reaches the UI at most this often.
    pub pull_frame: Duration,
    /// Maximum concurrent container actions across dashboard, list and detail requests.
    pub parallel: usize,
    /// How long a pull waits for the engine it started.
    pub engine_start: Duration,
}

impl Default for ActionOptions {
    fn default() -> Self {
        Self {
            pull_frame: Duration::from_millis(100),
            parallel: 4,
            engine_start: Duration::from_secs(180),
        }
    }
}

type Task<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

/// Called after a prune removed something, so wispd can trim the engine disk (#40).
pub type AfterPrune = Box<dyn Fn()>;

/// Opens a terminal with a shell in the container; returns the error to show.
pub type OpenTerminal = Box<dyn Fn(&Target) -> Result<(), String>>;

/// Asks wispd to start the engine.
pub type StartEngine = Box<dyn Fn()>;

/// What actions do outside the Docker API.
pub struct Hooks {
    pub after_prune: AfterPrune,
    pub open_terminal: OpenTerminal,
    pub start_engine: StartEngine,
}

impl Hooks {
    pub fn none() -> Self {
        Self {
            after_prune: Box::new(|| {}),
            open_terminal: Box::new(|_| Ok(())),
            start_engine: Box::new(|| {}),
        }
    }
}

/// A pull that waits for the engine it started.
struct PendingPull {
    reference: String,
    until: Instant,
}

fn publish_pull(sink: &Sink, reference: &str, phase: PullPhase) {
    sink(Update::Action(ActionUpdate::Pull(PullView::new(
        reference, phase,
    ))));
}

/// Runs the actions the user starts in the GUI. Requests only reach the Docker API while wispd
/// reports the engine running: any request on the relay would start a stopped engine (#36), so
/// the GUI answers with [`ActionUpdate::EngineRequired`] and offers to start it instead. A pull
/// is the exception: the user asked for an image, so it asks wispd to start the engine and
/// waits for it. Results show up through the events feed; failures go to a toast with Docker's
/// message.
pub async fn run(
    api: impl DockerControl + DockerObjects,
    options: ActionOptions,
    mut requests: engine_queue::Receiver<Request>,
    mut running: watch::Receiver<bool>,
    sink: Sink,
    hooks: Hooks,
) {
    let api = &api;
    let sink = &sink;
    let after_prune = &hooks.after_prune;
    let slots = Semaphore::new(options.parallel.max(1));
    let mut tasks: FuturesUnordered<Task<'_>> = FuturesUnordered::new();
    let mut cancel_pull: Option<oneshot::Sender<()>> = None;
    let mut pending: Option<PendingPull> = None;
    let mut watching = true;
    loop {
        tokio::select! {
            request = requests.recv() => {
                let Some(queued) = request else {
                    return;
                };
                if matches!(&queued.command, Request::Containers { .. }) && queued.stale() {
                    settle_unsent(queued.command, sink);
                    sink(Update::Action(ActionUpdate::Failed {
                        title: "Container action cancelled".to_owned(),
                        message: "The engine changed before the request was sent.".to_owned(),
                    }));
                    continue;
                }
                let request = queued.command;
                if let Request::EngineFailed(message) = &request {
                    if let Some(waiting) = pending.take() {
                        let mut progress = PullProgress::new(&waiting.reference);
                        progress.fail_with(PullFailure::Engine, message.clone());
                        sink(Update::Action(ActionUpdate::Pull(progress.view())));
                    }
                    continue;
                }
                if request == Request::CancelPull {
                    if let Some(waiting) = pending.take() {
                        info!(reference = waiting.reference, "pull cancelled before the engine ran");
                        let mut progress = PullProgress::new(&waiting.reference);
                        progress.cancel();
                        sink(Update::Action(ActionUpdate::Pull(progress.view())));
                    } else if let Some(cancel) = cancel_pull.take() {
                        let _ = cancel.send(());
                    }
                    continue;
                }
                if let Request::Pull(reference) = &request
                    && !*running.borrow()
                {
                    info!(reference, "starting the engine for a pull");
                    publish_pull(sink, reference, PullPhase::Starting);
                    (hooks.start_engine)();
                    pending = Some(PendingPull {
                        reference: reference.clone(),
                        until: Instant::now() + options.engine_start,
                    });
                    continue;
                }
                if !*running.borrow() {
                    info!("the engine is not running, not sending a Docker API request");
                    settle_unsent(request, sink);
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
                    request => tasks.push(Box::pin(execute(
                        api, options, request, sink, after_prune, &slots, queued.engine,
                    ))),
                }
            }
            changed = running.changed(), if pending.is_some() && watching => {
                watching = changed.is_ok();
                if *running.borrow_and_update()
                    && let Some(waiting) = pending.take()
                {
                    let (cancel, cancelled) = oneshot::channel();
                    cancel_pull = Some(cancel);
                    tasks.push(Box::pin(pull(api, options, waiting.reference, cancelled, sink)));
                }
            }
            () = deadline(pending.as_ref().map(|waiting| waiting.until)) => {
                if let Some(waiting) = pending.take() {
                    warn!(reference = waiting.reference, "the engine did not start for a pull");
                    let mut progress = PullProgress::new(&waiting.reference);
                    progress.fail_with(
                        PullFailure::Engine,
                        format!(
                            "The engine was not running after {} seconds.",
                            options.engine_start.as_secs(),
                        ),
                    );
                    sink(Update::Action(ActionUpdate::Pull(progress.view())));
                }
            }
            Some(()) = tasks.next(), if !tasks.is_empty() => {}
        }
    }
}

pub(crate) fn settle_unsent(request: Request, sink: &Sink) {
    if let Request::Containers {
        generation,
        targets,
        ..
    } = request
    {
        sink(Update::Action(ActionUpdate::ContainersSettled {
            generation,
            ids: targets.into_iter().map(|target| target.id).collect(),
        }));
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
    slots: &Semaphore,
    mut engine: watch::Receiver<bool>,
) {
    let update = match request {
        Request::Containers {
            generation,
            op,
            targets,
        } => {
            let settle = |ids| {
                sink(Update::Action(ActionUpdate::ContainersSettled {
                    generation,
                    ids,
                }));
            };
            let mut remaining: HashSet<_> = targets.iter().map(|t| t.id.as_str()).collect();
            let mut failed = Vec::new();
            let interrupted = Cell::new(false);
            let sent = Cell::new(0usize);
            let (interrupted, sent) = (&interrupted, &sent);
            let mut batches = futures_util::stream::iter(&targets)
                .take_while(|_| std::future::ready(!interrupted.get()))
                .map(|target| async move {
                    let _permit = slots.acquire().await.expect("the action pool stays open");
                    if interrupted.get() {
                        return None;
                    }
                    sent.set(sent.get() + 1);
                    let result = api.container(&target.id, op).await;
                    // Stop the batch before releasing this permit. Another target may
                    // already be waiting for it when the Docker health probe fails.
                    if matches!(result, Err(ApiError::ShutdownUnconfirmed)) {
                        interrupted.set(true);
                    }
                    Some((target, result))
                })
                .buffer_unordered(options.parallel.max(1))
                .ready_chunks(targets.len().max(1));
            loop {
                // A stop or coalesced restart invalidates the batch before another
                // API call can wake the engine.
                let batch = tokio::select! {
                    biased;
                    _ = engine.changed() => {
                        settle(remaining.into_iter().map(str::to_owned).collect());
                        break Some(ActionUpdate::Failed {
                            title: "Container action interrupted".to_owned(),
                            message: "The connection to the running engine ended.".to_owned(),
                        });
                    }
                    batch = batches.next() => batch,
                };
                let Some(batch) = batch else {
                    break failure(op.verb(), "container", &failed);
                };
                if interrupted.get() {
                    settle(remaining.into_iter().map(str::to_owned).collect());
                    let mut message = ApiError::ShutdownUnconfirmed.to_string();
                    match targets.len() - sent.get() {
                        0 => {}
                        1 => message.push_str(" 1 request was not sent."),
                        n => message.push_str(&format!(" {n} requests were not sent.")),
                    }
                    break Some(ActionUpdate::Failed {
                        title: format!("Could not confirm container {}", op.verb()),
                        message,
                    });
                }
                let mut ids = Vec::with_capacity(batch.len());
                for (target, result) in batch.into_iter().flatten() {
                    remaining.remove(target.id.as_str());
                    ids.push(target.id.clone());
                    if let Err(error) = result {
                        failed.push((target.name.as_str(), error));
                    }
                }
                settle(ids);
            }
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
        Request::InspectImage(id, generation) => {
            let detail = api
                .inspect_image(&id)
                .await
                .map_err(|error| error_message(&error));
            Some(ActionUpdate::ImageDetail(id, generation, detail))
        }
        Request::Volume(request) => object_actions::volume(api, request, after_prune).await,
        Request::Network(request) => object_actions::network(api, request).await,
        Request::Pull(_)
        | Request::CancelPull
        | Request::EngineFailed(_)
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
