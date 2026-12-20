use std::sync::Mutex;

use tokio::io::{AsyncWriteExt, duplex};
use wisp_agent_proto::{FileEventsReport, MountsReport};
use wisp_engine::{
    relay::{StartGate, http},
    rewrite::ContainerStart,
};
use wisp_platform::engine::{ConnectFuture, RequestFuture, Transport, TransportKind};

use super::*;

#[derive(Default)]
struct Agent {
    requests: Mutex<Vec<Vec<String>>>,
}

impl AgentControl for Agent {
    fn request(&self, request: Request) -> RequestFuture<'_> {
        Box::pin(async move {
            let Request::WatchMounts(sources) = request else {
                panic!("unexpected agent request");
            };
            let mut requests = self.requests.lock().expect("test request log is available");
            requests.push(sources.sources);
            if requests.len() == 1 {
                Err(AgentError::Failed("transient failure".into()))
            } else {
                Ok(AgentReply::Mounts(MountsReport::default()))
            }
        })
    }
}

struct Dockerd {
    paths: Arc<Mutex<Vec<String>>>,
    inspection: String,
}

impl Transport for Dockerd {
    fn kind(&self) -> TransportKind {
        TransportKind::StdioMux
    }

    fn connect(&self) -> ConnectFuture<'_> {
        let paths = self.paths.clone();
        let inspection = self.inspection.clone();
        Box::pin(async move {
            let (client, server) = duplex(4096);
            tokio::spawn(async move {
                let mut reader = BufReader::new(server);
                while let Some(head) = http::read_head(&mut reader)
                    .await
                    .expect("read mock Docker request")
                {
                    let request = http::parse_request(&head).expect("parse mock Docker request");
                    let body = if request.target == LIST_PATH {
                        "[]"
                    } else {
                        &inspection
                    };
                    paths
                        .lock()
                        .expect("test path log is available")
                        .push(request.target);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len(),
                    );
                    reader
                        .get_mut()
                        .write_all(response.as_bytes())
                        .await
                        .expect("write mock Docker reply");
                }
            });
            Ok(Box::new(client) as EngineStream)
        })
    }
}

fn session(agent: Arc<Agent>, docker: Arc<Dockerd>) -> Session {
    Session {
        control: agent,
        gets: DockerGets::new(docker),
        sender: NotificationSender::channel().0,
        watcher: None,
        roots: Roots::new(),
        pins_current: true,
        update: None,
        waiting: Vec::new(),
        batch: Batch::default(),
        gate: BindGate::default(),
        starting: HashMap::new(),
    }
}

#[tokio::test(start_paused = true)]
async fn watcher_overflow_is_bounded_and_signals_once_even_without_another_save() {
    let (sender, mut notifications) = NotificationSender::channel();
    for _ in 0..MAX_NOTIFICATIONS * 4 {
        sender.send(Ok(notify::Event::new(EventKind::Other)));
    }
    assert_eq!(notifications.len(), MAX_NOTIFICATIONS);
    while notifications.try_recv().is_ok() {}
    timeout(FLUSH_DELAY, sender.overflow.notified())
        .await
        .unwrap();
    assert!(
        timeout(FLUSH_DELAY, sender.overflow.notified())
            .await
            .is_err(),
    );
    sender.send(Ok(notify::Event::new(EventKind::Other)));
    assert!(notifications.try_recv().is_ok());
}

#[derive(Clone, Copy)]
enum EventFailure {
    Busy,
    Timeout,
    Invalid,
}

struct EventAgent {
    failures: Vec<EventFailure>,
    calls: Mutex<Vec<(Instant, Request)>>,
}

impl AgentControl for EventAgent {
    fn request(&self, request: Request) -> RequestFuture<'_> {
        Box::pin(async move {
            let registration = matches!(request, Request::WatchMounts(_));
            let attempt = {
                let mut calls = self.calls.lock().expect("test event log is available");
                calls.push((Instant::now(), request));
                calls.len() - 1
            };
            if registration {
                return Ok(AgentReply::Mounts(MountsReport::default()));
            }
            let code = match self.failures.get(attempt) {
                None => return Ok(AgentReply::FileEvents(FileEventsReport::default())),
                Some(EventFailure::Busy) => AgentErrorCode::NotReady,
                Some(EventFailure::Timeout) => return std::future::pending().await,
                Some(EventFailure::Invalid) => AgentErrorCode::InvalidArgument,
            };
            Err(AgentError::Agent(wisp_agent_proto::AgentError::new(
                code,
                "scripted file event failure",
            )))
        })
    }
}

fn flushing(failures: Vec<EventFailure>) -> (Session, Arc<EventAgent>) {
    let docker = Arc::new(Dockerd {
        paths: Arc::default(),
        inspection: String::new(),
    });
    let mut session = session(Arc::default(), docker);
    let agent = Arc::new(EventAgent {
        failures,
        calls: Mutex::default(),
    });
    session.control = agent.clone();
    session.roots = bind_roots(["/mnt/c/app"], "/mnt/");
    session.batch.set_roots(session.roots.clone());
    session.batch.add(
        Change::Content,
        std::path::Path::new(r"C:\app\edit.js"),
        Instant::now().into_std(),
        |_| batch::FileState::File(None, 1),
    );
    session.flush();
    (session, agent)
}

#[tokio::test(start_paused = true)]
async fn refused_and_timed_out_edits_retry_without_consuming_newer_saves() {
    for failure in [EventFailure::Busy, EventFailure::Timeout] {
        let (mut session, agent) = flushing(vec![failure]);
        let wait = match failure {
            EventFailure::Timeout => EVENTS_TIMEOUT,
            _ => Duration::ZERO,
        };
        assert!(
            timeout(wait + FLUSH_DELAY, session.finish_update())
                .await
                .is_err(),
        );
        assert_eq!(agent.calls.lock().unwrap().len(), 1);
        session.batch.add(
            Change::Content,
            std::path::Path::new(r"C:\app\next.js"),
            Instant::now().into_std(),
            |_| batch::FileState::File(None, 2),
        );
        session.finish_update().await;
        session.flush();
        session.finish_update().await;
        let calls = agent.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[1].0 - calls[0].0 >= wait + EVENT_RETRY_DELAYS[0]);
        assert_eq!(calls[0].1, calls[1].1);
        assert_eq!(
            calls[2].1,
            Request::FileEvents(ChangedPaths {
                paths: vec!["/mnt/c/app/next.js".to_owned()],
            }),
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_registration_supersedes_backoff_and_drops_obsolete_edits() {
    let (mut session, agent) = flushing(vec![EventFailure::Busy]);
    assert!(timeout(FLUSH_DELAY, session.finish_update()).await.is_err());
    session.apply_roots(Roots::new());
    timeout(FLUSH_DELAY, session.finish_update()).await.unwrap();
    assert!(session.pins_current);
    assert!(session.batch.is_empty());
    let calls = agent.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].1, Request::WatchMounts(MountSources::default()));
    assert!(calls[1].0 - calls[0].0 < EVENT_RETRY_DELAYS[0]);
}

#[tokio::test(start_paused = true)]
async fn event_retries_are_bounded_and_permanent_failures_are_final() {
    let (mut session, agent) = flushing(vec![EventFailure::Busy; 4]);
    session.finish_update().await;
    assert_eq!(agent.calls.lock().unwrap().len(), 3);
    assert!(session.batch.is_empty());
    let (mut session, agent) = flushing(vec![EventFailure::Invalid]);
    session.finish_update().await;
    assert_eq!(agent.calls.lock().unwrap().len(), 1);
    assert!(session.batch.is_empty());
}

#[tokio::test]
async fn one_unknown_id_needs_only_one_inspection_even_when_held_twice() {
    let id = "a".repeat(64);
    let docker = Arc::new(Dockerd {
        paths: Arc::default(),
        inspection: serde_json::json!({"Id": id, "Mounts": []}).to_string(),
    });
    let agent = Arc::new(Agent::default());
    let mut session = session(agent.clone(), docker.clone());
    assert!(session.pin_start(&id, "/mnt/").await);
    assert!(session.pin_start(&id, "/mnt/").await);
    assert_eq!(
        *docker.paths.lock().unwrap(),
        [format!("/containers/{id}/json")],
    );
    assert!(agent.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_full_id_from_the_listing_needs_no_docker_request() {
    let id = "a".repeat(64);
    let docker = Arc::new(Dockerd {
        paths: Arc::default(),
        inspection: String::new(),
    });
    let agent = Arc::new(Agent::default());
    let mut session = session(agent.clone(), docker.clone());
    let sources = vec!["/mnt/c/app".to_owned()];
    session.roots = bind_roots(["/mnt/c/app"], "/mnt/");
    session.gate.pinned(sources.clone());
    session.gate.listed([(id.clone(), vec![], sources)]);
    assert!(session.pin_start(&id, "/mnt/").await);
    assert!(docker.paths.lock().unwrap().is_empty());
    assert!(agent.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn names_short_ids_and_mismatched_inspections_need_a_listing() {
    let id = "a".repeat(64);
    let docker = Arc::new(Dockerd {
        paths: Arc::default(),
        inspection: serde_json::json!({"Id": "b".repeat(64), "Mounts": []}).to_string(),
    });
    let mut session = session(Arc::default(), docker.clone());
    assert!(!session.pin_start("web", "/mnt/").await);
    assert!(!session.pin_start(&id[..12], "/mnt/").await);
    assert!(!session.pin_start(&id, "/mnt/").await);
    assert_eq!(
        *docker.paths.lock().unwrap(),
        [format!("/containers/{id}/json")],
    );
    assert!(session.gate.known_sources(&id).is_none());
}

#[tokio::test]
async fn a_failed_agent_update_is_retried_without_relisting_or_dropping_other_watches() {
    let id = "a".repeat(64);
    let docker = Arc::new(Dockerd {
        paths: Arc::default(),
        inspection: serde_json::json!({
            "Id": id,
            "Mounts": [{"Type": "bind", "Source": "/mnt/c/app/src"}],
        })
        .to_string(),
    });
    let agent = Arc::new(Agent::default());
    let mut session = session(agent.clone(), docker.clone());
    let (holds, _held) = mpsc::unbounded_channel();
    session.gate.open_session(holds);
    let start = ContainerStart {
        container: id.clone(),
        restart: false,
    };
    // Simulate already installed Windows watches. No OS watchers are needed for this case.
    session.roots = bind_roots(["/mnt/c/app", "/mnt/d/other"], "/mnt/");
    session.pins_current = false;
    assert!(session.pin_start(&id, "/mnt/").await);
    session.finish_update().await;
    assert!(!session.pins_current);
    assert!(session.gate.hold(&start).is_some());
    assert!(session.pin_start(&id, "/mnt/").await);
    session.finish_update().await;
    assert!(session.pins_current);
    assert!(session.gate.hold(&start).is_none());
    assert!(session.pin_start(&id, "/mnt/").await);
    assert_eq!(
        *docker.paths.lock().unwrap(),
        [format!("/containers/{id}/json")],
    );
    let expected = vec!["/mnt/c/app".to_owned(), "/mnt/d/other".to_owned()];
    assert_eq!(
        *agent.requests.lock().unwrap(),
        [expected.clone(), expected],
    );
}

#[derive(Default)]
struct SlowRegistration {
    requests: Mutex<Vec<Vec<String>>>,
}

impl AgentControl for SlowRegistration {
    fn request(&self, request: Request) -> RequestFuture<'_> {
        Box::pin(async move {
            let Request::WatchMounts(sources) = request else {
                panic!("unexpected agent request");
            };
            let empty = sources.sources.is_empty();
            self.requests
                .lock()
                .expect("registration history mutex poisoned")
                .push(sources.sources);
            if !empty {
                std::future::pending::<()>().await;
            }
            Ok(AgentReply::Mounts(MountsReport::default()))
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_stopped_project_supersedes_a_slow_registration_before_its_timeout() {
    let docker = Arc::new(Dockerd {
        paths: Arc::default(),
        inspection: String::new(),
    });
    let mut session = session(Arc::default(), docker);
    let agent = Arc::new(SlowRegistration::default());
    session.control = agent.clone();
    // Pretend the Windows watch already exists without accessing the host filesystem.
    let roots = bind_roots(["/mnt/c/src"], "/mnt/");
    session.roots = roots.clone();
    session.pins_current = false;
    session.apply_roots(roots.clone());
    let (done, mut completed) = tokio::sync::oneshot::channel();
    session.wait_or_release(vec![("src".into(), done)]);
    assert!(
        timeout(Duration::from_millis(5), session.finish_update())
            .await
            .is_err(),
    );
    assert!(!session.pins_current);
    assert!(matches!(
        completed.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty),
    ));
    session.apply_roots(roots);
    assert!(
        timeout(Duration::from_millis(5), session.finish_update())
            .await
            .is_err(),
    );
    assert!(session.relist("/mnt/").await);
    timeout(Duration::from_millis(5), session.finish_update())
        .await
        .unwrap();
    assert!(session.pins_current);
    assert!(session.roots.is_empty());
    assert!(completed.try_recv().is_ok());
    assert_eq!(
        *agent.requests.lock().unwrap(),
        [vec!["/mnt/c/src".to_owned()], vec![]],
    );
}

#[tokio::test(start_paused = true)]
async fn a_container_without_drive_mounts_does_not_wait_behind_another_project() {
    let docker = Arc::new(Dockerd {
        paths: Arc::default(),
        inspection: String::new(),
    });
    let mut session = session(Arc::default(), docker);
    session.control = Arc::new(SlowRegistration::default());
    session.roots = bind_roots(["/mnt/c/src"], "/mnt/");
    session.pins_current = false;
    session.apply_roots(session.roots.clone());
    let id = "b".repeat(64);
    session.gate.inspected(&id, vec![]);
    let (done, mut completed) = oneshot::channel();
    session.wait_or_release(vec![(id, done)]);
    assert!(completed.try_recv().is_ok());
    assert!(session.update.is_some());
}

#[tokio::test(start_paused = true)]
async fn a_held_start_expires_even_without_more_docker_events() {
    let docker = Arc::new(Dockerd {
        paths: Arc::default(),
        inspection: String::new(),
    });
    let mut session = session(Arc::default(), docker);
    assert!(session.next_relist(None).is_none());
    let now = Instant::now();
    session.hold(
        Hold {
            container: "web".into(),
            done: None,
        },
        &mut Vec::new(),
    );
    assert_eq!(session.next_relist(None), Some(now + STARTING_TTL));
    assert_eq!(session.next_relist(Some(now)), Some(now));
    at(session.next_relist(None)).await;
    assert!(session.relist("/mnt/").await);
    assert!(session.starting.is_empty());
    assert!(session.next_relist(None).is_none());
}
