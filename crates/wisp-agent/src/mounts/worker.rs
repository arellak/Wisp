//! Keep slow directory I/O off the control loop. Only the newest watch set
//! matters, and file events belong to the registration that preceded them.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use tokio::sync::{mpsc, oneshot};
use wisp_agent_proto::{AgentError, AgentErrorCode, Reply, Request};

use super::{PinFs, Pins};

const QUEUE_DEPTH: usize = 8;
type MountResult = Result<(Reply, bool), AgentError>;

pub(crate) struct MountWorker {
    queue: mpsc::Sender<Job>,
    generation: Arc<AtomicU64>,
}

struct Job {
    request: Request,
    generation: u64,
    done: oneshot::Sender<MountResult>,
}

impl MountWorker {
    fn channel() -> (Self, mpsc::Receiver<Job>) {
        // Keep one extra slot for the final release when file events are disabled.
        let (queue, receiver) = mpsc::channel(QUEUE_DEPTH + 1);
        (
            Self {
                queue,
                generation: Arc::default(),
            },
            receiver,
        )
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn start(fs: impl PinFs + Send + 'static) -> Self {
        let (worker, mut queue) = Self::channel();
        let generation = Arc::clone(&worker.generation);
        // One owner for all pins. Even a slow 9P close runs off the runtime
        // thread. This worker never holds the carrier or a stream open.
        tokio::task::spawn_blocking(move || {
            let mut pins = Pins::new(fs);
            while let Some(job) = queue.blocking_recv() {
                job.apply(&mut pins, &generation);
            }
        });
        worker
    }

    pub(crate) fn submit(
        &self,
        request: Request,
    ) -> Result<oneshot::Receiver<MountResult>, AgentError> {
        let permit = self.queue.try_reserve().map_err(|_| {
            AgentError::new(
                AgentErrorCode::NotReady,
                "file event worker is unavailable or busy",
            )
        })?;
        if self.queue.capacity() == 0
            && !matches!(&request, Request::WatchMounts(m) if m.sources.is_empty())
        {
            return Err(AgentError::new(
                AgentErrorCode::NotReady,
                "file event worker is busy",
            ));
        }
        let generation = if matches!(request, Request::WatchMounts(_)) {
            self.generation
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1)
        } else {
            self.generation.load(Ordering::Acquire)
        };
        let (done, receiver) = oneshot::channel();
        permit.send(Job {
            request,
            generation,
            done,
        });
        Ok(receiver)
    }
}

impl Drop for MountWorker {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

impl Job {
    fn apply(self, pins: &mut Pins<impl PinFs>, generation: &AtomicU64) {
        let cancelled = || generation.load(Ordering::Acquire) != self.generation;
        let result = if cancelled() {
            None
        } else {
            let partial = pins.truncated();
            let reply = match self.request {
                Request::WatchMounts(m) => Reply::Mounts(pins.watch_until(m.sources, cancelled)),
                Request::FileEvents(c) => Reply::FileEvents(pins.changed_until(c.paths, cancelled)),
                _ => {
                    let _ = self.done.send(Err(AgentError::new(
                        AgentErrorCode::Internal,
                        "not a mount request",
                    )));
                    return;
                }
            };
            (!cancelled()).then_some((reply, !partial && pins.truncated()))
        };
        let _ = self.done.send(result.ok_or_else(|| {
            AgentError::new(
                AgentErrorCode::NotReady,
                "file event registration superseded",
            )
        }));
    }
}

#[cfg(test)]
mod tests {
    use wisp_agent_proto::{ChangedPaths, MountSources};

    use super::*;
    use crate::mounts::tests::FakeFs;

    fn watch(sources: &[&str]) -> Request {
        Request::WatchMounts(MountSources {
            sources: sources.iter().map(|s| (*s).to_owned()).collect(),
        })
    }

    fn change() -> Request {
        Request::FileEvents(ChangedPaths {
            paths: vec!["/src/a".into()],
        })
    }

    #[tokio::test]
    async fn a_replacement_supersedes_queued_scans_and_old_file_events() {
        let (worker, queue) = MountWorker::channel();
        let first = worker.submit(watch(&["/src"])).unwrap();
        let edit = worker.submit(change()).unwrap();
        let new = worker.submit(watch(&["/app"])).unwrap();
        let fs = FakeFs::with(&["/src", "/app"], &["/src/a"]);
        let mut pins = Pins::new(&fs);
        let mut queue = queue;
        for _ in 0..3 {
            queue
                .try_recv()
                .unwrap()
                .apply(&mut pins, &worker.generation);
        }
        for stale in [first, edit] {
            assert!(matches!(
                stale.await.unwrap(),
                Err(AgentError {
                    code: AgentErrorCode::NotReady,
                    ..
                }),
            ));
        }
        assert!(matches!(new.await.unwrap(), Ok((Reply::Mounts(report), _)) if report.pinned == 1));
        assert!(pins.dirs.contains_key("/app"));
        assert!(!pins.dirs.contains_key("/src"));
    }

    #[tokio::test]
    async fn disabling_watches_can_always_supersede_a_full_queue() {
        let (worker, mut queue) = MountWorker::channel();
        let fs = FakeFs::with(&["/src"], &["/src/a"]);
        let mut pins = Pins::new(&fs);
        pins.watch(vec!["/src".into()]);
        let stale: Vec<_> = (0..QUEUE_DEPTH)
            .map(|_| worker.submit(change()).unwrap())
            .collect();
        let release = worker.submit(watch(&[])).unwrap();
        while let Ok(job) = queue.try_recv() {
            job.apply(&mut pins, &worker.generation);
        }
        for edit in stale {
            assert!(edit.await.unwrap().is_err());
        }
        assert!(release.await.unwrap().is_ok());
        assert_eq!(pins.pinned(), 0);
    }

    #[tokio::test]
    async fn an_overloaded_queue_never_invalidates_an_accepted_update() {
        let (worker, mut queue) = MountWorker::channel();
        let accepted = worker.submit(watch(&["/src"])).unwrap();
        let events: Vec<_> = (1..QUEUE_DEPTH)
            .map(|_| worker.submit(change()).unwrap())
            .collect();
        assert!(worker.submit(watch(&["/app"])).is_err());
        let fs = FakeFs::with(&["/src"], &["/src/a"]);
        let mut pins = Pins::new(&fs);
        queue
            .try_recv()
            .unwrap()
            .apply(&mut pins, &worker.generation);
        assert!(accepted.await.unwrap().is_ok());
        let generation = Arc::clone(&worker.generation);
        drop(worker);
        queue.try_recv().unwrap().apply(&mut pins, &generation);
        assert!(events.into_iter().next().unwrap().await.unwrap().is_err());
    }
}
