//! Bounded, opt-in short tasks on the running WSL agent. Normal Docker requests
//! never enter this service. Slow image exports stay off the carrier thread.

mod cache;
mod image;
mod mounts;
mod network;
mod run;
#[cfg(test)]
mod tests;

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    sync::OnceCell,
    task::{JoinSet, spawn_blocking},
};
use wisp_agent_proto::{
    AgentError, AgentErrorCode, AgentMessage, Reply, RequestId,
    task::{MAX_PARALLEL, TaskRequest, TaskResult},
};

use crate::{carrier::Outbox, log::Logger};

const MAX_ACTIVE: usize = MAX_PARALLEL as usize;
type SharedStore = Arc<OnceCell<Arc<cache::Store>>>;

#[derive(Default)]
pub(super) struct Tasks {
    pub version: Option<wisp_agent_proto::ProtocolVersion>,
    store: SharedStore,
    stop: Arc<AtomicBool>,
    workers: JoinSet<()>,
}

impl Tasks {
    pub fn submit(
        &mut self,
        id: RequestId,
        request: TaskRequest,
        outbox: Outbox,
        logger: Logger,
    ) -> Result<(), AgentError> {
        request
            .validate()
            .map_err(|why| AgentError::new(AgentErrorCode::InvalidArgument, why))?;
        while let Some(done) = self.workers.try_join_next() {
            if let Err(e) = done {
                logger.warn(format!("fast task worker failed: {e}"));
            }
        }
        if !self
            .version
            .is_some_and(|v| v.supports(request.required_version()))
            || self.stop.load(Ordering::Acquire)
        {
            return Err(AgentError::new(
                AgentErrorCode::Unsupported,
                "fast tasks unavailable",
            ));
        }
        if self.workers.len() >= MAX_ACTIVE {
            return Err(AgentError::new(
                AgentErrorCode::NotReady,
                "four fast tasks already active",
            ));
        }
        let store = self.store.clone();
        let stop = self.stop.clone();
        self.workers.spawn(async move {
            let result = handle(store, request, stop)
                .await
                .map(Reply::FastTask)
                .map_err(|e| AgentError::new(AgentErrorCode::Io, e.to_string()));
            let reply = AgentMessage::Response {
                id,
                outcome: result.into(),
            };
            if let Err(e) = outbox.control(&reply).await {
                logger.warn(format!("cannot deliver fast task result: {e}"));
            }
        });
        Ok(())
    }

    pub async fn shutdown(&mut self, logger: &Logger) {
        self.stop.store(true, Ordering::Release);
        while let Some(done) = self.workers.join_next().await {
            if let Err(e) = done {
                logger.warn(format!("fast task worker failed: {e}"));
            }
        }
        if let Some(cache) = self.store.get()
            && let Err(e) = cache.shutdown().await
        {
            logger.warn(format!("fast task cleanup failed: {e}"));
        }
    }
}

async fn handle(
    store: SharedStore,
    request: TaskRequest,
    stop: Arc<AtomicBool>,
) -> io::Result<TaskResult> {
    // Leave room inside the daemon deadline for the task, cleanup and reply.
    // In particular, never launch an expired request after a queue of cold misses.
    let deadline = Instant::now() + Duration::from_secs(90);
    let missing = || {
        io::Error::new(
            io::ErrorKind::NotFound,
            "image is not prepared in this engine",
        )
    };
    // A prepared-only call must never cause journal recovery, an import or
    // a Docker lookup, even on the first request after a restart.
    if matches!(
        &request,
        TaskRequest::RunPrepared { .. } | TaskRequest::RunPeer { prepared: true, .. },
    ) && store.get().is_none()
    {
        return Err(missing());
    }
    let cache = store
        .get_or_try_init(|| async {
            let stopping = stop.clone();
            spawn_blocking(move || cache::Store::open(stopping))
                .await
                .map_err(io::Error::other)?
                .map(Arc::new)
        })
        .await?
        .clone();
    cache::check_ready(&stop, deadline)?;
    match request {
        TaskRequest::Prepare { image, slots } => {
            let lease = cache.image(image, stop.clone(), deadline).await?;
            cache::check_ready(&stop, deadline)?;
            spawn_blocking(move || {
                cache::check_ready(&stop, deadline)?;
                cache.prepare(lease, usize::from(slots), &stop, deadline)
            })
            .await
            .map_err(io::Error::other)??;
        }
        TaskRequest::Prune {} => cache.prune().await?,
        TaskRequest::Run { image, argv } => {
            let root = cache.image(image, stop.clone(), deadline).await?;
            return run::execute(cache, root, argv, stop, deadline, None).await;
        }
        TaskRequest::RunPrepared { image, argv } => {
            let root = cache.lookup(&image)?.ok_or_else(missing)?;
            return run::execute(cache, root, argv, stop, deadline, None).await;
        }
        TaskRequest::RunPeer {
            image,
            argv,
            prepared,
            port,
            bridge,
            fresh,
        } => {
            let root = if prepared {
                cache.lookup(&image)?.ok_or_else(missing)?
            } else {
                cache.image(image, stop.clone(), deadline).await?
            };
            cache::check_ready(&stop, deadline)?;
            let peer = cache.networks.request(port, bridge, fresh, stop.clone());
            return run::execute(cache, root, argv, stop, deadline, Some(peer)).await;
        }
    }
    Ok(TaskResult::default())
}
