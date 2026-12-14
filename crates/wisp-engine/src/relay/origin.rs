//! Who starts the engine lazily (GH-171): the process behind the connection whose request began
//! the start, kept for as long as the engine run it started lasts.

use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::watch;
use tracing::debug;
use wisp_core::{
    EngineState,
    state::{ApiClient, LazyStart},
};
use wisp_platform::vm_memory::{self, ProcessEntry};

use super::http;
use crate::rewrite::request_summary;

/// The process behind a Docker API connection, when the endpoint can tell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Origin {
    pub pid: Option<u32>,
    /// The connection came through the WSL bridge from another distro (GH-225).
    pub wsl_client: bool,
}

/// A request that starts the engine when it is stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartCause {
    pub origin: Origin,
    /// See [`request_summary`].
    pub request: String,
}

impl StartCause {
    pub fn of(origin: Origin, head: &[u8]) -> Self {
        Self::from_request(origin, http::parse_request(head).ok().as_ref())
    }

    pub(super) fn from_request(origin: Origin, head: Option<&http::RequestHead>) -> Self {
        let request = head.map_or_else(
            || "an unreadable request".to_owned(),
            |request| request_summary(&request.method, &request.target),
        );
        Self { origin, request }
    }
}

impl Default for StartCause {
    fn default() -> Self {
        Self {
            origin: Origin::default(),
            request: "an unknown request".to_owned(),
        }
    }
}

/// Names the client from a snapshot of all processes. It blocks for the snapshot; a failure
/// leaves the name out.
pub fn identify(origin: Origin) -> ApiClient {
    let Some(pid) = origin.pid else {
        return ApiClient::default();
    };
    match vm_memory::list_processes() {
        Ok(processes) => identify_in(pid, &processes),
        Err(e) => {
            debug!(pid, error = %e, "cannot list processes to name a Docker API client");
            ApiClient {
                pid: Some(pid),
                ..ApiClient::default()
            }
        }
    }
}

fn identify_in(pid: u32, processes: &[ProcessEntry]) -> ApiClient {
    let find = |pid: u32| processes.iter().find(|process| process.pid == pid);
    let Some(client) = find(pid) else {
        return ApiClient {
            pid: Some(pid),
            ..ApiClient::default()
        };
    };
    let parent = if ApiClient::is_front_end(&client.exe) && client.parent_pid != pid {
        find(client.parent_pid).map(|parent| parent.exe.clone())
    } else {
        None
    };
    ApiClient {
        pid: Some(pid),
        exe: Some(client.exe.clone()),
        parent,
    }
}

pub(super) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The last lazy start, kept while the engine run it started lasts, so an engine started any
/// other way never shows an old cause.
#[derive(Debug, Default)]
pub struct StartRecord {
    last: watch::Sender<Option<LazyStart>>,
}

impl StartRecord {
    pub fn subscribe(&self) -> watch::Receiver<Option<LazyStart>> {
        self.last.subscribe()
    }

    pub fn last(&self) -> Option<LazyStart> {
        self.last.borrow().clone()
    }

    /// Keeps `start` once the engine it started runs, until the engine leaves `running`.
    pub async fn keep_while_running(
        &self,
        start: LazyStart,
        mut states: watch::Receiver<EngineState>,
    ) {
        let kept = self.last.send_if_modified(|last| {
            let running = *states.borrow_and_update() == EngineState::Running;
            if running {
                *last = Some(start.clone());
            }
            running
        });
        if !kept {
            return;
        }
        let _ = states
            .wait_for(|state| *state != EngineState::Running)
            .await;
        self.last.send_if_modified(|last| {
            let ours = last.as_ref() == Some(&start);
            if ours {
                *last = None;
            }
            ours
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn process(pid: u32, parent_pid: u32, exe: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent_pid,
            exe: exe.to_owned(),
        }
    }

    fn client(pid: u32, exe: Option<&str>, parent: Option<&str>) -> ApiClient {
        ApiClient {
            pid: Some(pid),
            exe: exe.map(str::to_owned),
            parent: parent.map(str::to_owned),
        }
    }

    #[test]
    fn a_front_end_is_named_with_its_parent() {
        let processes = [
            process(10, 1, "pwsh.exe"),
            process(20, 10, "docker.exe"),
            process(30, 1, "com.docker.backend.exe"),
            process(40, 99, "docker-compose.exe"),
            process(50, 50, "docker.exe"),
        ];
        assert_eq!(
            identify_in(20, &processes),
            client(20, Some("docker.exe"), Some("pwsh.exe")),
        );
        assert_eq!(
            identify_in(30, &processes),
            client(30, Some("com.docker.backend.exe"), None),
        );
        assert_eq!(
            identify_in(40, &processes),
            client(40, Some("docker-compose.exe"), None),
            "the parent has exited",
        );
        assert_eq!(
            identify_in(50, &processes),
            client(50, Some("docker.exe"), None),
        );
        assert_eq!(identify_in(60, &processes), client(60, None, None));
        assert_eq!(identify_in(60, &processes).to_string(), "pid 60");
    }

    #[test]
    fn a_client_without_pid_is_unknown() {
        assert_eq!(identify(Origin::default()).to_string(), "unknown client");
    }

    #[cfg(windows)]
    #[test]
    fn identifies_the_own_process() {
        let me = identify(Origin {
            pid: Some(std::process::id()),
            ..Origin::default()
        });
        assert_eq!(me.pid, Some(std::process::id()));
        let exe = me.exe.unwrap();
        assert!(exe.to_ascii_lowercase().ends_with(".exe"), "{exe}");
    }

    #[test]
    fn a_start_cause_summarizes_the_request() {
        let origin = Origin {
            pid: Some(7),
            ..Origin::default()
        };
        let cause = StartCause::of(
            origin,
            b"GET /v1.47/containers/json?all=1 HTTP/1.1\r\nHost: docker\r\n\r\n",
        );
        assert_eq!(cause.request, "GET /containers/json");
        assert_eq!(cause.origin, origin);
        assert_eq!(
            StartCause::of(origin, b"nonsense\r\n\r\n").request,
            "an unreadable request",
        );
    }

    fn lazy_start(request: &str) -> LazyStart {
        LazyStart {
            at: 1,
            client: ApiClient::default(),
            request: request.to_owned(),
        }
    }

    #[tokio::test]
    async fn the_record_lasts_while_the_engine_runs() {
        let record = Arc::new(StartRecord::default());
        let states = watch::Sender::new(EngineState::Running);
        let kept = tokio::spawn({
            let record = record.clone();
            let states = states.subscribe();
            async move {
                record
                    .keep_while_running(lazy_start("GET /info"), states)
                    .await
            }
        });
        let mut last = record.subscribe();
        last.wait_for(Option::is_some).await.unwrap();
        assert_eq!(record.last(), Some(lazy_start("GET /info")));
        states.send_replace(EngineState::Stopping);
        kept.await.unwrap();
        assert_eq!(record.last(), None);
    }

    #[tokio::test]
    async fn a_start_that_did_not_reach_running_is_not_kept() {
        let record = StartRecord::default();
        let states = watch::Sender::new(EngineState::Stopped);
        record
            .keep_while_running(lazy_start("GET /info"), states.subscribe())
            .await;
        assert_eq!(record.last(), None);
    }

    #[tokio::test]
    async fn an_old_run_does_not_clear_a_newer_start() {
        let record = Arc::new(StartRecord::default());
        let first = watch::Sender::new(EngineState::Running);
        let old = tokio::spawn({
            let record = record.clone();
            let states = first.subscribe();
            async move {
                record
                    .keep_while_running(lazy_start("GET /info"), states)
                    .await
            }
        });
        record.subscribe().wait_for(Option::is_some).await.unwrap();
        let second = watch::Sender::new(EngineState::Running);
        let new = tokio::spawn({
            let record = record.clone();
            let states = second.subscribe();
            async move {
                record
                    .keep_while_running(lazy_start("POST /build"), states)
                    .await
            }
        });
        record
            .subscribe()
            .wait_for(|last| last.as_ref().is_some_and(|s| s.request == "POST /build"))
            .await
            .unwrap();
        first.send_replace(EngineState::Stopped);
        old.await.unwrap();
        assert_eq!(record.last(), Some(lazy_start("POST /build")));
        second.send_replace(EngineState::Stopped);
        new.await.unwrap();
        assert_eq!(record.last(), None);
    }
}
