use std::{collections::BTreeSet, future::pending, mem, time::Duration};

use futures_util::StreamExt;
use tokio::{
    sync::watch,
    time::{Instant, sleep, sleep_until},
};
use tracing::{debug, info, warn};

use super::{
    api::{ApiError, DockerApi, snapshot},
    events::{Refresh, plan},
};
use crate::{
    services::{Sink, Update},
    state::resources::{Change, FeedStatus, Scope},
};

#[derive(Debug, Clone, Copy)]
pub struct FeedOptions {
    pub retry_min: Duration,
    pub retry_max: Duration,
    /// How long events gather before the lists they touched are read again.
    pub refresh_delay: Duration,
    /// Changes are sent to the UI at most once per frame.
    pub frame: Duration,
    /// Events from this long before the engine's clock was read are replayed, so none fall
    /// between the initial lists and the subscription, which bollard sends only when the stream is
    /// first polled. Replays are harmless: the lists are re-read after them.
    pub replay: Duration,
    /// Above this many changed containers, all containers are listed instead of a filtered list.
    pub max_filtered: usize,
}

impl Default for FeedOptions {
    fn default() -> Self {
        Self {
            retry_min: Duration::from_millis(250),
            retry_max: Duration::from_secs(5),
            refresh_delay: Duration::from_millis(100),
            frame: Duration::from_millis(16),
            replay: Duration::from_secs(2),
            max_filtered: 50,
        }
    }
}

/// Keeps the resource lists in sync with the engine through `/events`.
///
/// The feed talks to the Docker API only while `running` is true, which follows wispd's engine
/// state: a request to the relay would otherwise start a stopped engine (lazy start, #36). While
/// the engine runs, the feed holds one `GET /events` request open. Idle shutdown (#37) must not
/// count that request as activity; when the engine stops, the feed closes it and stays silent
/// until wispd reports the engine running again.
pub async fn run(
    api: impl DockerApi,
    options: FeedOptions,
    mut running: watch::Receiver<bool>,
    sink: Sink,
) {
    let mut shown = None;
    let mut status = |sink: &Sink, next: FeedStatus| {
        if shown.as_ref() != Some(&next) {
            sink(Update::Feed(next.clone()));
            shown = Some(next);
        }
    };
    loop {
        if !*running.borrow_and_update() {
            status(&sink, FeedStatus::Idle);
            sink(Update::Resources(vec![Change::Clear]));
            if running.wait_for(|running| *running).await.is_err() {
                return;
            }
        }
        status(&sink, FeedStatus::Loading);
        let mut retry = options.retry_min;
        loop {
            let error = tokio::select! {
                biased;
                // A new Running event may be a whole stop/start coalesced by wispd.
                // Replace the stream and lists even when the latest value is true.
                changed = running.changed() => match changed {
                    Ok(()) => break,
                    Err(_) => return,
                },
                error = session(&api, &options, &sink, &mut status, &mut retry) => error,
            };
            warn!(error = %error, retry_in = ?retry, "lost the Docker API, resyncing");
            status(&sink, FeedStatus::Reconnecting(error.to_string()));
            tokio::select! {
                biased;
                changed = running.changed() => match changed {
                    Ok(()) => break,
                    Err(_) => return,
                },
                () = sleep(retry) => {}
            }
            retry = (retry * 2).min(options.retry_max);
        }
    }
}

async fn session(
    api: &impl DockerApi,
    options: &FeedOptions,
    sink: &Sink,
    status: &mut impl FnMut(&Sink, FeedStatus),
    retry: &mut Duration,
) -> ApiError {
    let now = match api.engine_time().await {
        Ok(now) => now,
        Err(error) => return error,
    };
    let mut events = api.events(now - options.replay);
    let snapshot = match snapshot(api).await {
        Ok(snapshot) => snapshot,
        Err(error) => return error,
    };
    info!(
        containers = snapshot.containers.len(),
        images = snapshot.images.len(),
        "loaded the Docker resources",
    );
    sink(Update::Resources(vec![Change::Reset(Box::new(snapshot))]));
    status(sink, FeedStatus::Live);
    *retry = options.retry_min;

    let mut batch = Vec::new();
    let mut flush_at = None;
    let mut pending = Pending::default();
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(event)) => {
                    let plan = plan(event);
                    if let Some(change) = plan.change {
                        batch.push(change);
                        flush_at.get_or_insert_with(|| Instant::now() + options.frame);
                    }
                    if let Some(refresh) = plan.refresh {
                        pending.add(refresh, Instant::now() + options.refresh_delay);
                    }
                }
                Some(Err(error)) => return error,
                None => return ApiError::StreamEnded,
            },
            () = deadline(flush_at) => {
                flush_at = None;
                publish(sink, &mut batch);
            }
            () = deadline(pending.due) => {
                match mem::take(&mut pending).read(api, options.max_filtered).await {
                    Ok(changes) => {
                        batch.extend(changes);
                        flush_at = None;
                        publish(sink, &mut batch);
                    }
                    Err(error) => return error,
                }
            }
        }
    }
}

fn publish(sink: &Sink, batch: &mut Vec<Change>) {
    debug!(changes = batch.len(), "resource update");
    sink(Update::Resources(mem::take(batch)));
}

pub(super) async fn deadline(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}

/// Lists to re-read, gathered from a burst of events (e.g. `compose up` with 20 services).
#[derive(Debug, Default)]
struct Pending {
    containers: BTreeSet<String>,
    images: bool,
    volumes: bool,
    networks: bool,
    due: Option<Instant>,
}

impl Pending {
    fn add(&mut self, refresh: Refresh, due: Instant) {
        match refresh {
            Refresh::Container(id) => {
                self.containers.insert(id);
            }
            Refresh::Images => self.images = true,
            Refresh::Volumes => self.volumes = true,
            Refresh::Networks => self.networks = true,
        }
        self.due.get_or_insert(due);
    }

    async fn read(
        self,
        api: &impl DockerApi,
        max_filtered: usize,
    ) -> Result<Vec<Change>, ApiError> {
        let mut changes = Vec::new();
        if self.containers.len() > max_filtered {
            changes.push(Change::Containers {
                scope: Scope::All,
                items: api.containers(None).await?,
            });
        } else if !self.containers.is_empty() {
            let ids: Vec<String> = self.containers.into_iter().collect();
            let items = api.containers(Some(&ids)).await?;
            changes.push(Change::Containers {
                scope: Scope::Ids(ids),
                items,
            });
        }
        if self.images {
            changes.push(Change::Images(api.images().await?));
        }
        if self.volumes {
            changes.push(Change::Volumes(api.volumes().await?));
        }
        if self.networks {
            changes.push(Change::Networks(api.networks().await?));
        }
        Ok(changes)
    }
}
