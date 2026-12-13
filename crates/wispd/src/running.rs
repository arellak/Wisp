//! Keeps the tray's container list current: dockerd's container events trigger a fresh list,
//! instead of waiting for the idle monitor's next poll (GH-284).

use std::{sync::Arc, time::Duration};

use tokio::{
    io::AsyncReadExt,
    sync::watch,
    time::{sleep, timeout},
};
use tracing::debug;
use wisp_core::EngineState;
use wisp_platform::{EngineHost, engine::Transport};

use crate::containers::{Listed, RunningContainer, get_json, open_events, running};

/// `{"type":["container"],"event":["start","die","pause","unpause","rename","destroy"]}`, URL-encoded.
const EVENTS_PATH: &str = "/events?filters=%7B%22type%22%3A%5B%22container%22%5D%2C%22event%22%3A%5B%22start%22%2C%22die%22%2C%22pause%22%2C%22unpause%22%2C%22rename%22%2C%22destroy%22%5D%7D";
const LIST_PATH: &str = "/containers/json";
const SETTLE: Duration = Duration::from_millis(250);
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const EVENTS_TIMEOUT: Duration = Duration::from_secs(10);

pub struct RunningFollower<H> {
    engine: Arc<H>,
    running: watch::Sender<Vec<RunningContainer>>,
}

impl<H: EngineHost> RunningFollower<H> {
    pub fn new(engine: Arc<H>, running: watch::Sender<Vec<RunningContainer>>) -> Self {
        Self { engine, running }
    }

    pub async fn run(self) {
        let mut states = self.engine.subscribe();
        loop {
            let up = *states.borrow_and_update() == EngineState::Running;
            if up {
                if !self.follow(&mut states).await {
                    return;
                }
            } else {
                self.running.send_if_modified(|list| {
                    let had = !list.is_empty();
                    list.clear();
                    had
                });
                if states.changed().await.is_err() {
                    return;
                }
            }
        }
    }

    /// Returns `false` once the engine's state can no longer be observed.
    async fn follow(&self, states: &mut watch::Receiver<EngineState>) -> bool {
        loop {
            if let Some(transport) = self.engine.transport() {
                match timeout(EVENTS_TIMEOUT, open_events(&*transport, EVENTS_PATH)).await {
                    Ok(Ok(mut events)) => {
                        self.relist(&*transport).await;
                        let mut buf = [0u8; 4096];
                        loop {
                            tokio::select! {
                                changed = states.changed() => return changed.is_ok(),
                                read = events.read(&mut buf) => match read {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        sleep(SETTLE).await;
                                        self.relist(&*transport).await;
                                    }
                                },
                            }
                        }
                    }
                    Ok(Err(e)) => debug!(error = %e, "cannot follow dockerd's container events"),
                    Err(_) => debug!("dockerd's container events did not answer"),
                }
            }
            tokio::select! {
                changed = states.changed() => return changed.is_ok(),
                () = sleep(RECONNECT_DELAY) => {}
            }
        }
    }

    async fn relist(&self, transport: &dyn Transport) {
        let listed = match transport.connect().await {
            Ok(stream) => get_json::<_, Vec<Listed>>(stream, LIST_PATH).await,
            Err(e) => Err(e.into()),
        };
        match listed {
            Ok(listed) => {
                let next = running(&listed);
                self.running.send_if_modified(|list| {
                    let changed = *list != next;
                    *list = next;
                    changed
                });
            }
            Err(e) => debug!(error = %e, "cannot list the engine's containers"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::{
        io::{AsyncWriteExt, BufReader, DuplexStream, duplex},
        sync::mpsc,
    };
    use wisp_engine::relay::http;
    use wisp_platform::{
        HostError,
        engine::{ConnectFuture, EngineStream, TransportKind},
    };

    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    struct Dockerd {
        names: Mutex<Vec<(&'static str, &'static str)>>,
        events: Mutex<Option<mpsc::UnboundedSender<DuplexStream>>>,
    }

    impl Dockerd {
        fn list(&self) -> String {
            let items: Vec<String> = self
                .names
                .lock()
                .unwrap()
                .iter()
                .map(|(id, name)| {
                    format!(r#"{{"Id":"{id}","Names":["/{name}"],"State":"running"}}"#)
                })
                .collect();
            format!("[{}]", items.join(","))
        }
    }

    struct FakeTransport(Arc<Dockerd>);

    impl Transport for FakeTransport {
        fn kind(&self) -> TransportKind {
            TransportKind::StdioMux
        }

        fn connect(&self) -> ConnectFuture<'_> {
            let dockerd = self.0.clone();
            Box::pin(async move {
                let (ours, mut theirs) = duplex(1 << 16);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut theirs);
                    let head = http::read_head(&mut reader).await.unwrap().unwrap();
                    drop(reader);
                    let line = String::from_utf8_lossy(&head).into_owned();
                    let path = line.split_whitespace().nth(1).unwrap().to_owned();
                    if path.starts_with("/events?") {
                        theirs
                            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                            .await
                            .unwrap();
                        if let Some(events) = dockerd.events.lock().unwrap().as_ref() {
                            let _ = events.send(theirs);
                        }
                        return;
                    }
                    let body = dockerd.list();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len(),
                    );
                    theirs.write_all(response.as_bytes()).await.unwrap();
                    theirs.shutdown().await.unwrap();
                });
                Ok(Box::new(ours) as EngineStream)
            })
        }
    }

    struct FakeEngine {
        state: watch::Sender<EngineState>,
        dockerd: Arc<Dockerd>,
    }

    impl EngineHost for FakeEngine {
        fn state(&self) -> EngineState {
            self.state.borrow().clone()
        }

        fn subscribe(&self) -> watch::Receiver<EngineState> {
            self.state.subscribe()
        }

        async fn refresh(&self) -> EngineState {
            self.state()
        }

        async fn start(&self) -> Result<(), HostError> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), HostError> {
            Ok(())
        }

        fn transport(&self) -> Option<Arc<dyn Transport>> {
            Some(Arc::new(FakeTransport(self.dockerd.clone())))
        }
    }

    async fn names(list: &mut watch::Receiver<Vec<RunningContainer>>) -> Vec<String> {
        timeout(Duration::from_secs(5), list.changed())
            .await
            .expect("the list changes")
            .unwrap();
        list.borrow_and_update()
            .iter()
            .map(|c| c.name.clone())
            .collect()
    }

    #[tokio::test]
    async fn a_started_container_reaches_the_list_on_its_event() {
        let (streams, mut opened) = mpsc::unbounded_channel();
        let dockerd = Arc::new(Dockerd {
            names: Mutex::new(vec![(A, "web")]),
            events: Mutex::new(Some(streams)),
        });
        let engine = Arc::new(FakeEngine {
            state: watch::Sender::new(EngineState::Running),
            dockerd: dockerd.clone(),
        });
        let running = watch::Sender::new(Vec::new());
        let mut list = running.subscribe();
        let task = tokio::spawn(RunningFollower::new(engine.clone(), running).run());

        let mut events = opened.recv().await.unwrap();
        assert_eq!(names(&mut list).await, ["web"]);

        dockerd.names.lock().unwrap().push((B, "wisp-detach"));
        events
            .write_all(b"{\"Type\":\"container\",\"Action\":\"start\"}\n")
            .await
            .unwrap();
        assert_eq!(names(&mut list).await, ["web", "wisp-detach"]);

        engine.state.send_replace(EngineState::Stopped);
        assert!(names(&mut list).await.is_empty());

        drop(events);
        task.abort();
    }
}
