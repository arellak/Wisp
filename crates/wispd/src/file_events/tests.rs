use std::sync::Mutex;

use tokio::io::{AsyncWriteExt, duplex};
use wisp_agent_proto::MountsReport;
use wisp_engine::{
    relay::{StartGate, http},
    rewrite::ContainerStart,
};
use wisp_platform::engine::{AgentError, ConnectFuture, RequestFuture, Transport, TransportKind};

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
        sender: mpsc::unbounded_channel().0,
        watcher: None,
        roots: Roots::new(),
        pins_current: true,
        batch: Batch::default(),
        gate: BindGate::default(),
        starting: HashMap::new(),
    }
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
    assert!(!session.pins_current);
    assert!(session.gate.hold(&start).is_some());
    assert!(session.pin_start(&id, "/mnt/").await);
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
