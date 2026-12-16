use std::{
    collections::VecDeque,
    io,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, DuplexStream, ReadBuf, duplex},
    sync::watch,
    time::timeout,
};
use wisp_platform::wsl::WslHostPaths;

use super::*;
use crate::rewrite::PathRewriter;

const LIMIT: Duration = Duration::from_secs(5);

struct FakeUpstream(Mutex<Option<EngineStream>>);

struct CountWrites(DuplexStream, Arc<AtomicUsize>);

impl AsyncRead for CountWrites {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for CountWrites {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.0).poll_write(cx, buf);
        if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl Upstream for FakeUpstream {
    async fn connect(&self) -> Result<EngineStream, UpstreamError> {
        self.0.lock().unwrap().take().ok_or(UpstreamError::Stopped)
    }
}

/// Returns the client end and the dockerd end of a relayed connection.
fn relayed() -> (DuplexStream, DuplexStream) {
    let (client, dockerd, _) = relayed_with_activity();
    (client, dockerd)
}

fn relayed_with_activity() -> (DuplexStream, DuplexStream, Arc<Activity>) {
    relayed_with_capacity(1 << 20)
}

fn relayed_with_capacity(capacity: usize) -> (DuplexStream, DuplexStream, Arc<Activity>) {
    let (client, relay_client) = duplex(capacity);
    let (relay_upstream, dockerd) = duplex(1 << 20);
    let relay = Relay::new(
        FakeUpstream(Mutex::new(Some(Box::new(relay_upstream)))),
        Arc::new(PathRewriter::new(WslHostPaths::default())),
    );
    let activity = relay.activity();
    tokio::spawn(async move { relay.serve(relay_client).await });
    (client, dockerd, activity)
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    timeout(LIMIT, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

async fn read_message(stream: &mut DuplexStream) -> (Vec<u8>, Vec<u8>) {
    let mut reader = BufReader::new(stream);
    let head = timeout(LIMIT, http::read_head(&mut reader))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let framing = match http::parse_request(&head) {
        Ok(request) => request.framing().unwrap(),
        Err(_) => http::parse_response(&head).unwrap().framing(false).unwrap(),
    };
    let body = timeout(LIMIT, http::read_body(framing, &mut reader, 1 << 20))
        .await
        .unwrap()
        .unwrap();
    assert!(reader.buffer().is_empty(), "read past the message");
    (head, body)
}

async fn read_to_end(stream: &mut DuplexStream) -> Vec<u8> {
    let mut out = Vec::new();
    timeout(LIMIT, stream.read_to_end(&mut out))
        .await
        .unwrap()
        .unwrap();
    out
}

#[tokio::test]
async fn small_complete_messages_use_one_write_each_without_swallowing_the_next_request() {
    let (mut client, downstream) = duplex(4096);
    let (upstream, mut dockerd) = duplex(4096);
    let requests = Arc::new(AtomicUsize::new(0));
    let responses = Arc::new(AtomicUsize::new(0));
    let relay = Relay::new(
        FakeUpstream(Mutex::new(Some(Box::new(CountWrites(
            upstream,
            requests.clone(),
        ))))),
        Arc::new(PathRewriter::new(WslHostPaths::default())),
    );
    let downstream = CountWrites(downstream, responses.clone());
    tokio::spawn(async move { relay.serve(downstream).await });

    let bodies = [
        ("/v1.47/containers/create", r#"{"Image":"alpine"}"#),
        ("/v1.47/exec/abc/start", r#"{"Detach":false}"#),
        ("/v1.47/exec/def/start", r#"{"Detach":true}"#),
    ];
    let pipeline: String = bodies
        .iter()
        .map(|(path, body)| {
            format!(
                "POST {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            )
        })
        .collect();
    client.write_all(pipeline.as_bytes()).await.unwrap();
    for (path, body) in bodies {
        let (head, received) = read_message(&mut dockerd).await;
        assert!(head.starts_with(format!("POST {path} ").as_bytes()));
        assert_eq!(received, body.as_bytes());
        dockerd
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
            .await
            .unwrap();
        assert_eq!(read_message(&mut client).await.1, b"{}");
    }
    assert_eq!(requests.load(Ordering::Relaxed), bodies.len());
    assert_eq!(responses.load(Ordering::Relaxed), bodies.len());
}

#[tokio::test]
async fn a_buffered_chunked_reply_includes_trailers_but_stops_at_the_next_head() {
    let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    let body = b"1;ext=value\r\n{\r\n1\r\n}\r\n0\r\nTrailer: ok\r\n\r\n";
    let next = b"HTTP/1.1 204 No Content\r\n\r\n";
    let bytes = [body.as_slice(), next.as_slice()].concat();
    let mut reader = BufReader::new(bytes.as_slice());
    reader.fill_buf().await.unwrap();
    let (writer, mut peer) = duplex(4096);
    let writes = Arc::new(AtomicUsize::new(0));
    let mut writer = CountWrites(writer, writes.clone());
    forward_message(head.to_vec(), Framing::Chunked, &mut reader, &mut writer)
        .await
        .unwrap();
    drop(writer);
    assert_eq!(
        read_to_end(&mut peer).await,
        [head.as_slice(), body].concat(),
    );
    assert_eq!(reader.buffer(), next);
    assert_eq!(writes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_partial_exec_body_goes_through_before_the_rest_arrives() {
    let (mut client, mut dockerd) = relayed();
    let first = b"POST /exec/abc/start HTTP/1.1\r\nContent-Length: 2\r\n\r\n{";
    client.write_all(first).await.unwrap();
    let mut received = vec![0; first.len()];
    timeout(LIMIT, dockerd.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, first);
    client.write_all(b"}").await.unwrap();
    assert_eq!(
        timeout(LIMIT, dockerd.read_u8()).await.unwrap().unwrap(),
        b'}',
    );
}

#[tokio::test]
async fn keep_alive_requests_pass_through() {
    let (mut client, mut dockerd) = relayed();
    for _ in 0..2 {
        client
            .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
            .await
            .unwrap();
        let (head, body) = read_message(&mut dockerd).await;
        assert_eq!(head, b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n");
        assert!(body.is_empty());
        dockerd
            .write_all(b"HTTP/1.1 200 OK\r\nApi-Version: 1.52\r\nContent-Length: 2\r\n\r\nOK")
            .await
            .unwrap();
        let (head, body) = read_message(&mut client).await;
        assert!(head.starts_with(b"HTTP/1.1 200 OK\r\nApi-Version: 1.52"));
        assert_eq!(body, b"OK");
    }
}

#[tokio::test]
async fn a_chunked_create_body_is_rewritten_with_a_new_length() {
    let (mut client, mut dockerd) = relayed();
    let json = br#"{"Image":"alpine","HostConfig":{"Binds":["C:\\src:/app"]}}"#;
    let mut request = b"POST /v1.47/containers/create HTTP/1.1\r\nHost: docker\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n".to_vec();
    for part in json.chunks(10) {
        request.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        request.extend_from_slice(part);
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"0\r\n\r\n");
    client.write_all(&request).await.unwrap();
    let (head, body) = read_message(&mut dockerd).await;
    let head = String::from_utf8(head).unwrap();
    assert!(
        !head.to_ascii_lowercase().contains("transfer-encoding"),
        "{head}",
    );
    assert!(
        head.contains(&format!("Content-Length: {}\r\n", body.len())),
        "{head}",
    );
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["HostConfig"]["Binds"][0], "/mnt/c/src:/app");
}

async fn read_interim(stream: &mut DuplexStream) -> Vec<u8> {
    let mut interim = vec![0; http::CONTINUE.len()];
    timeout(LIMIT, stream.read_exact(&mut interim))
        .await
        .expect("an interim response in time")
        .unwrap();
    interim
}

/// GH-200: the relay buffers a create body for path translation before dockerd sees the
/// request, so the client's `Expect: 100-continue` is answered by the relay.
#[tokio::test]
async fn a_rewritten_create_that_expects_100_continue_gets_it_once() {
    let (mut client, mut dockerd) = relayed();
    let json = br#"{"Image":"alpine","HostConfig":{"Binds":["C:\\src:/app"]}}"#;
    let head = format!(
        "POST /v1.47/containers/create HTTP/1.1\r\nHost: docker\r\nExpect: 100-continue\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        json.len(),
    );
    client.write_all(head.as_bytes()).await.unwrap();
    assert_eq!(read_interim(&mut client).await, http::CONTINUE);
    client.write_all(json).await.unwrap();

    let (head, body) = read_message(&mut dockerd).await;
    let head = String::from_utf8(head).unwrap();
    assert!(!head.to_ascii_lowercase().contains("expect"), "{head}");
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["HostConfig"]["Binds"][0], "/mnt/c/src:/app");
    dockerd
        .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}")
        .await
        .unwrap();
    let (head, body) = read_message(&mut client).await;
    assert!(
        head.starts_with(b"HTTP/1.1 201 Created"),
        "one final response, no second interim",
    );
    assert_eq!(body, b"{}");
}

#[tokio::test]
async fn a_streamed_body_that_expects_100_continue_gets_dockerds_answer() {
    let (mut client, dockerd) = relayed();
    let body = b"image tarball";
    let head = format!(
        "POST /images/load HTTP/1.1\r\nHost: docker\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n",
        body.len(),
    );
    client.write_all(head.as_bytes()).await.unwrap();
    let mut dockerd = BufReader::new(dockerd);
    let received = timeout(LIMIT, http::read_head(&mut dockerd))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8(received)
            .unwrap()
            .contains("Expect: 100-continue"),
    );
    dockerd.get_mut().write_all(http::CONTINUE).await.unwrap();
    assert_eq!(read_interim(&mut client).await, http::CONTINUE);
    client.write_all(body).await.unwrap();
    let received = timeout(
        LIMIT,
        http::read_body(Framing::Length(body.len() as u64), &mut dockerd, 1 << 20),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(received, body);
    dockerd
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut client).await;
    assert!(head.starts_with(b"HTTP/1.1 200 OK"));
}

#[tokio::test]
async fn an_oversized_create_that_expects_100_continue_is_refused_at_once() {
    let (mut client, _dockerd) = relayed();
    let head = format!(
        "POST /containers/create HTTP/1.1\r\nHost: docker\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n",
        MAX_REWRITE_BODY + 1,
    );
    client.write_all(head.as_bytes()).await.unwrap();
    let (head, _) = read_message(&mut client).await;
    assert!(
        head.starts_with(b"HTTP/1.1 413 "),
        "{}",
        String::from_utf8_lossy(&head),
    );
}

#[tokio::test]
async fn a_rewrite_error_is_a_docker_error_and_the_connection_stays_usable() {
    let (mut client, mut dockerd) = relayed();
    let json = br#"{"HostConfig":{"Binds":["./src:/app"]}}"#;
    let request = format!(
        "POST /containers/create HTTP/1.1\r\nHost: docker\r\nContent-Length: {}\r\n\r\n",
        json.len(),
    );
    client.write_all(request.as_bytes()).await.unwrap();
    client.write_all(json).await.unwrap();
    let (head, body) = read_message(&mut client).await;
    assert!(head.starts_with(b"HTTP/1.1 400 "));
    let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("invalid volume specification: './src:/app'"),
    );

    client
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut dockerd).await;
    assert!(
        head.starts_with(b"GET /_ping "),
        "the refused request never reached dockerd",
    );
}

#[tokio::test]
async fn other_bodies_stream_unchanged() {
    let (mut client, mut dockerd) = relayed();
    let body = vec![7u8; 3 * COPY_BUFFER + 5];
    let head = format!(
        "POST /images/load HTTP/1.1\r\nHost: docker\r\nContent-Length: {}\r\n\r\n",
        body.len(),
    );
    let writer = tokio::spawn({
        let body = body.clone();
        async move {
            client.write_all(head.as_bytes()).await.unwrap();
            client.write_all(&body).await.unwrap();
            client
        }
    });
    let (_, received) = read_message(&mut dockerd).await;
    assert_eq!(received, body);
    writer.await.unwrap();
}

#[tokio::test]
async fn an_upgraded_attach_is_a_raw_stream_with_half_close() {
    let (mut client, mut dockerd) = relayed();
    client
        .write_all(b"POST /v1.47/containers/abc/attach?stream=1&stdin=1&stdout=1 HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut dockerd).await;
    assert!(head.starts_with(b"POST /v1.47/containers/abc/attach"));
    dockerd
        .write_all(b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n")
        .await
        .unwrap();
    let mut reader = BufReader::new(&mut client);
    let head = http::read_head(&mut reader).await.unwrap().unwrap();
    assert!(head.starts_with(b"HTTP/1.1 101 UPGRADED"));
    drop(reader);

    client.write_all(b"hi\n").await.unwrap();
    client.shutdown().await.unwrap();
    assert_eq!(
        read_to_end(&mut dockerd).await,
        b"hi\n",
        "stdin EOF reaches dockerd",
    );
    dockerd.write_all(b"hi\n").await.unwrap();
    dockerd.shutdown().await.unwrap();
    assert_eq!(read_to_end(&mut client).await, b"hi\n");
}

#[tokio::test]
async fn empty_stdin_during_the_101_write_keeps_the_response_alive() {
    // Keep the 101 write in flight when the client closes its write side.
    // The guest cannot produce the response until that EOF has arrived.
    let (mut client, mut dockerd, _) = relayed_with_capacity(16);
    client
        .write_all(b"POST /exec/id/start HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Length: 2\r\n\r\n{}")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    let upgrade = b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n";
    dockerd.write_all(upgrade).await.unwrap();
    let mut status = [0; 12];
    timeout(LIMIT, client.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&status, b"HTTP/1.1 101");
    client.shutdown().await.unwrap();
    assert!(read_to_end(&mut dockerd).await.is_empty());
    dockerd.write_all(b"after EOF").await.unwrap();
    dockerd.shutdown().await.unwrap();
    let bytes = read_to_end(&mut client).await;
    assert_eq!(bytes, [&upgrade[status.len()..], b"after EOF"].concat());
}

#[tokio::test]
async fn a_close_delimited_response_is_a_raw_stream() {
    let (mut client, mut dockerd) = relayed();
    client
        .write_all(b"POST /exec/abc/start HTTP/1.1\r\nHost: docker\r\nContent-Length: 2\r\n\r\n{}")
        .await
        .unwrap();
    let (_, body) = read_message(&mut dockerd).await;
    assert_eq!(body, b"{}");
    dockerd
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\noutput",
        )
        .await
        .unwrap();
    client.write_all(b"input").await.unwrap();
    let mut input = [0; 5];
    timeout(LIMIT, dockerd.read_exact(&mut input))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&input, b"input");
    dockerd.shutdown().await.unwrap();
    let rest = read_to_end(&mut client).await;
    assert!(rest.ends_with(b"\r\n\r\noutput"));
}

#[tokio::test]
async fn chunked_responses_stream_until_the_last_chunk() {
    let (mut client, mut dockerd) = relayed();
    client
        .write_all(b"GET /containers/abc/logs?follow=1 HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    dockerd
        .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nline1\r\n")
        .await
        .unwrap();
    let mut first = vec![0; 64];
    let read = timeout(LIMIT, client.read(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert!(
        first[..read].ends_with(b"5\r\nline1\r\n"),
        "a chunk is forwarded before the response ends",
    );
    dockerd.write_all(b"0\r\n\r\n").await.unwrap();
    let mut last = [0; 5];
    timeout(LIMIT, client.read_exact(&mut last))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&last, b"0\r\n\r\n");

    client
        .write_all(b"HEAD /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut dockerd).await;
    assert!(head.starts_with(b"HEAD /_ping"));
    dockerd
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
        .await
        .unwrap();
    client
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut dockerd).await;
    assert!(
        head.starts_with(b"GET /_ping"),
        "the HEAD response ended without a body",
    );
}

#[tokio::test]
async fn an_unreachable_engine_is_a_json_503() {
    let (mut client, relay_client) = duplex(1 << 16);
    let relay = Relay::new(
        FakeUpstream(Mutex::new(None)),
        Arc::new(PathRewriter::new(WslHostPaths::default())),
    );
    tokio::spawn(async move { relay.serve(relay_client).await });
    client
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let response = String::from_utf8(read_to_end(&mut client).await).unwrap();
    assert!(
        response.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
        "{response}",
    );
    assert!(response.contains("Connection: close\r\n"));
    assert!(response.ends_with(r#"{"message":"Wisp engine is stopped. Run `wisp start`."}"#));
}

#[tokio::test]
async fn activity_counts_requests_and_streams() {
    let (mut client, mut dockerd, activity) = relayed_with_activity();
    client
        .write_all(b"GET /containers/c1/logs?follow=1 HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    assert_eq!(activity.usage().requests, 1);
    dockerd
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n")
        .await
        .unwrap();
    eventually("the logs stream is counted", || {
        activity.usage().streams == 1 && activity.usage().requests == 0
    })
    .await;
    dockerd.shutdown().await.unwrap();
    read_to_end(&mut client).await;
    eventually("the stream is no longer counted", || {
        activity.usage().streams == 0
    })
    .await;
}

#[tokio::test]
async fn an_open_events_stream_is_not_counted() {
    let (mut client, mut dockerd, activity) = relayed_with_activity();
    client
        .write_all(b"GET /v1.52/events HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    assert_eq!(activity.usage().requests, 0);
    dockerd
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n")
        .await
        .unwrap();
    dockerd
        .write_all(b"{\"Type\":\"container\"}\n")
        .await
        .unwrap();
    let mut seen = Vec::new();
    while !seen.ends_with(b"\"container\"}\n") {
        let mut chunk = [0u8; 256];
        let n = timeout(LIMIT, client.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "the events stream ended early");
        seen.extend_from_slice(&chunk[..n]);
    }
    let usage = activity.usage();
    assert_eq!((usage.requests, usage.streams), (0, 0));
    dockerd.shutdown().await.unwrap();
    read_to_end(&mut client).await;
}

async fn ping_once(client: &mut DuplexStream, dockerd: &mut DuplexStream) {
    client
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(dockerd).await;
    dockerd
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .await
        .unwrap();
    read_message(client).await;
}

#[tokio::test]
async fn an_idle_keep_alive_connection_has_no_request_in_flight() {
    let (mut client, mut dockerd, activity) = relayed_with_activity();
    ping_once(&mut client, &mut dockerd).await;
    eventually(
        "the finished request is no longer counted (TC-26-1)",
        || activity.usage().requests == 0,
    )
    .await;
}

#[tokio::test]
async fn an_upstream_close_between_requests_closes_the_client() {
    let (mut client, mut dockerd) = relayed();
    ping_once(&mut client, &mut dockerd).await;
    drop(dockerd);
    assert!(
        read_to_end(&mut client).await.is_empty(),
        "the client connection closes without a response (TC-26-2)",
    );
}

/// Hands out queued dockerd connections in order and reports a switchable availability.
#[derive(Clone, Default)]
struct LazyUpstream {
    streams: Arc<Mutex<VecDeque<EngineStream>>>,
    running: Arc<watch::Sender<bool>>,
    connects: Arc<AtomicUsize>,
}

impl Upstream for LazyUpstream {
    async fn connect(&self) -> Result<EngineStream, UpstreamError> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        let stream = self.streams.lock().unwrap().pop_front();
        self.start();
        stream.ok_or(UpstreamError::Stopped)
    }

    fn availability(&self) -> Availability {
        if *self.running.borrow() {
            Availability::Running
        } else {
            Availability::OnDemand
        }
    }

    async fn running(&self) {
        let _ = self.running.subscribe().wait_for(|running| *running).await;
    }
}

impl LazyUpstream {
    fn dockerd(&self) -> DuplexStream {
        let (relay_upstream, dockerd) = duplex(1 << 16);
        self.streams
            .lock()
            .unwrap()
            .push_back(Box::new(relay_upstream));
        dockerd
    }

    fn connects(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }

    fn client(&self, relay: &Arc<Relay<Self>>) -> DuplexStream {
        let (client, relay_client) = duplex(1 << 16);
        let relay = relay.clone();
        tokio::spawn(async move { relay.serve(relay_client).await });
        client
    }

    fn start(&self) {
        self.running.send_replace(true);
    }

    fn stop(&self) {
        self.running.send_replace(false);
    }
}

fn lazy_relay() -> (LazyUpstream, Arc<Relay<LazyUpstream>>) {
    let upstream = LazyUpstream::default();
    let relay = Arc::new(Relay::new(
        upstream.clone(),
        Arc::new(PathRewriter::new(WslHostPaths::default())),
    ));
    (upstream, relay)
}

#[tokio::test]
async fn a_keep_alive_request_during_the_idle_stop_reaches_the_restarted_engine() {
    let (upstream, relay) = lazy_relay();
    let activity = relay.activity();
    let mut dockerd = upstream.dockerd();
    let mut client = upstream.client(&relay);
    client
        .write_all(b"GET /a HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    dockerd
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .await
        .unwrap();
    read_message(&mut client).await;
    eventually("the first request ended", || activity.usage().requests == 0).await;

    let stop = activity.quiesce(Duration::ZERO).unwrap();
    client
        .write_all(
            b"POST /containers/x/start HTTP/1.1\r\nHost: docker\r\nContent-Length: 0\r\n\r\n",
        )
        .await
        .unwrap();
    drop(dockerd);
    upstream.stop();
    let mut restarted = upstream.dockerd();
    drop(stop);

    let (head, _) = read_message(&mut restarted).await;
    assert!(
        head.starts_with(b"POST /containers/x/start "),
        "the request waited for the stop and went to a new connection (GH-81 TC-1)",
    );
    restarted
        .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut client).await;
    assert!(head.starts_with(b"HTTP/1.1 204 "));
    assert_eq!(upstream.connects(), 2);
}

const EVENTS: &[u8] = b"GET /v1.52/events HTTP/1.1\r\nHost: docker\r\n\r\n";

#[tokio::test]
async fn an_events_request_waits_for_the_engine_instead_of_starting_it() {
    let (upstream, relay) = lazy_relay();
    let mut watcher = upstream.client(&relay);
    watcher.write_all(EVENTS).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        upstream.connects(),
        0,
        "the events request did not start the engine (GH-84 TC-1)",
    );
    assert_eq!(upstream.availability(), Availability::OnDemand);

    let mut started = upstream.dockerd();
    let mut events = upstream.dockerd();
    let mut client = upstream.client(&relay);
    client
        .write_all(b"GET /containers/json HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut started).await;
    assert!(head.starts_with(b"GET /containers/json "));
    let (head, _) = read_message(&mut events).await;
    assert!(
        head.starts_with(b"GET /v1.52/events "),
        "the held request is forwarded once another request started the engine",
    );
    assert_eq!(upstream.connects(), 2);
}

#[tokio::test]
async fn an_events_request_during_the_idle_stop_does_not_restart_the_engine() {
    let (upstream, relay) = lazy_relay();
    let activity = relay.activity();
    upstream.start();
    let stop = activity.quiesce(Duration::ZERO).unwrap();
    let mut watcher = upstream.client(&relay);
    watcher.write_all(EVENTS).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    upstream.stop();
    drop(stop);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(upstream.connects(), 0, "the stopped engine stays stopped");

    let mut events = upstream.dockerd();
    upstream.start();
    let (head, _) = read_message(&mut events).await;
    assert!(head.starts_with(b"GET /v1.52/events "));
}

const PING_ANSWER: &[u8] =
    b"HTTP/1.1 200 OK\r\nApi-Version: 1.52\r\nOstype: linux\r\nContent-Length: 2\r\n\r\nOK";

#[tokio::test]
async fn cached_ping_closes_without_waking_the_engine() {
    let (upstream, relay) = lazy_relay();
    relay
        .pings
        .remember(&http::parse_response(PING_ANSWER).unwrap());
    let before = relay.activity().usage();
    for (request, body) in [
        (
            "HEAD /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n",
            "",
        ),
        (
            "GET /v1.52/_ping HTTP/1.1\r\nHost: docker\r\ncOnNeCtIoN: keep-alive, ClOsE\r\n\r\n",
            "OK",
        ),
        (
            "GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: keep-alive\r\nConnection: close\r\n\r\n\
             GET /containers/json HTTP/1.1\r\nHost: docker\r\n\r\n",
            "OK",
        ),
        ("GET /_ping HTTP/1.0\r\n\r\n", "OK"),
        (
            "HEAD /_ping HTTP/1.0\r\nConnection: close, keep-alive\r\n\r\n",
            "",
        ),
    ] {
        let mut client = upstream.client(&relay);
        client.write_all(request.as_bytes()).await.unwrap();
        // Keep the write side open. The cached reply must end the session itself.
        let response = String::from_utf8(read_to_end(&mut client).await).unwrap();
        let (head, received) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.lines().any(|line| line == "Connection: close"));
        assert!(head.contains("Api-Version: 1.52"));
        assert_eq!(received, body);
        assert_eq!(upstream.connects(), 0);
        assert_eq!(relay.activity().usage(), before);
    }
}

#[tokio::test]
async fn cached_ping_preserves_persistent_connections() {
    let (upstream, relay) = lazy_relay();
    relay
        .pings
        .remember(&http::parse_response(PING_ANSWER).unwrap());
    for (version, tokens) in [("1.0", "KeEp-AlIvE"), ("1.1", "x-close, keep-alive")] {
        let mut client = upstream.client(&relay);
        let request =
            format!("GET /_ping HTTP/{version}\r\nHost: docker\r\nConnection: {tokens}\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();
        let (head, body) = read_message(&mut client).await;
        let head = String::from_utf8(head).unwrap();
        assert_eq!(body, b"OK");
        assert!(!head.contains("Connection: close"));
        if version == "1.0" {
            assert!(head.contains("Connection: keep-alive"));
        }
        client
            .write_all(b"HEAD /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let response = String::from_utf8(read_to_end(&mut client).await).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("Connection: close\r\n"));
        assert!(response.ends_with("\r\n\r\n"));
        assert_eq!(upstream.connects(), 0);
    }
}

#[tokio::test]
async fn a_stopped_engine_answers_pings_like_dockerd_did_without_starting() {
    let (upstream, relay) = lazy_relay();
    let activity = relay.activity();

    let mut dockerd = upstream.dockerd();
    let mut client = upstream.client(&relay);
    client
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut dockerd).await;
    assert!(
        head.starts_with(b"GET /_ping"),
        "the first ping ever starts the engine: there is no answer to copy yet",
    );
    dockerd.write_all(PING_ANSWER).await.unwrap();
    read_message(&mut client).await;
    drop(dockerd);
    read_to_end(&mut client).await;

    upstream.stop();
    let mut client = upstream.client(&relay);
    for _ in 0..3 {
        client
            .write_all(b"HEAD /v1.52/_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(&mut client);
        let head = http::read_head(&mut reader).await.unwrap().unwrap();
        let head = String::from_utf8(head).unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains("Api-Version: 1.52\r\n"), "{head}");
        assert!(head.contains("Content-Length: 0\r\n"), "{head}");
    }
    assert_eq!(
        upstream.availability(),
        Availability::OnDemand,
        "pings did not start the engine",
    );
    assert_eq!(activity.usage().requests, 0);

    let mut dockerd = upstream.dockerd();
    client
        .write_all(b"GET /containers/json HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let (head, _) = read_message(&mut dockerd).await;
    assert!(
        head.starts_with(b"GET /containers/json"),
        "the first real request on the connection starts the engine",
    );
}

#[tokio::test(start_paused = true)]
async fn pings_through_a_running_engine_are_not_usage() {
    let (mut client, mut dockerd, activity) = relayed_with_activity();
    let before = activity.usage().last;
    tokio::time::advance(Duration::from_secs(30)).await;
    ping_once(&mut client, &mut dockerd).await;
    assert_eq!(activity.usage().last, before);
    client
        .write_all(b"GET /info HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    assert!(activity.usage().last > before);
}

#[tokio::test]
async fn a_client_that_leaves_a_silent_stream_ends_it() {
    let (mut client, mut dockerd, activity) = relayed_with_activity();
    client
        .write_all(b"GET /events HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    dockerd
        .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
        .await
        .unwrap();
    let mut reader = BufReader::new(&mut client);
    http::read_head(&mut reader).await.unwrap().unwrap();
    drop(reader);
    drop(client);
    read_to_end(&mut dockerd).await;
    eventually(
        "the abandoned events request is no longer in flight",
        || activity.usage().requests == 0,
    )
    .await;
}

struct HeldStarts {
    asked: Mutex<Vec<ContainerStart>>,
    release: watch::Receiver<bool>,
}

impl StartGate for HeldStarts {
    fn hold(&self, start: &ContainerStart) -> Option<StartHold> {
        self.asked.lock().unwrap().push(start.clone());
        let mut release = self.release.clone();
        Some(Box::pin(async move {
            let _ = release.wait_for(|released| *released).await;
        }))
    }
}

fn gated() -> (
    DuplexStream,
    DuplexStream,
    Arc<HeldStarts>,
    watch::Sender<bool>,
) {
    let (client, relay_client) = duplex(1 << 20);
    let (relay_upstream, dockerd) = duplex(1 << 20);
    let (release, released) = watch::channel(false);
    let gate = Arc::new(HeldStarts {
        asked: Mutex::default(),
        release: released,
    });
    let relay = Relay::new(
        FakeUpstream(Mutex::new(Some(Box::new(relay_upstream)))),
        Arc::new(PathRewriter::new(WslHostPaths::default())),
    )
    .with_start_gate(gate.clone());
    tokio::spawn(async move { relay.serve(relay_client).await });
    (client, dockerd, gate, release)
}

const START: &[u8] =
    b"POST /v1.52/containers/web/start HTTP/1.1\r\nHost: docker\r\nContent-Length: 0\r\n\r\n";

#[tokio::test]
async fn a_container_start_waits_for_its_gate() {
    let (mut client, mut dockerd, gate, release) = gated();
    client
        .write_all(b"GET /containers/json HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    dockerd
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]")
        .await
        .unwrap();
    read_message(&mut client).await;
    assert!(
        gate.asked.lock().unwrap().is_empty(),
        "only starts are gated",
    );

    client.write_all(START).await.unwrap();
    eventually("the gate was asked", || {
        !gate.asked.lock().unwrap().is_empty()
    })
    .await;
    let mut byte = [0u8; 1];
    assert!(
        timeout(Duration::from_millis(200), dockerd.read(&mut byte))
            .await
            .is_err(),
        "dockerd saw the start before the gate opened (GH-74 TC-74-3)",
    );
    release.send_replace(true);
    let (head, _) = read_message(&mut dockerd).await;
    assert_eq!(head, START);
    assert_eq!(
        gate.asked.lock().unwrap().as_slice(),
        [ContainerStart {
            container: "web".to_owned(),
            restart: false,
        }],
    );
}

#[tokio::test(start_paused = true)]
async fn a_start_goes_ahead_when_its_gate_stays_closed() {
    let (mut client, mut dockerd, _gate, _release) = gated();
    let sent = tokio::time::Instant::now();
    client.write_all(START).await.unwrap();
    let (head, _) = read_message(&mut dockerd).await;
    assert_eq!(head, START);
    assert!(sent.elapsed() >= START_HOLD_LIMIT);
}

struct CauseUpstream {
    causes: Mutex<Vec<StartCause>>,
    stream: Mutex<Option<EngineStream>>,
}

impl Upstream for CauseUpstream {
    async fn connect(&self) -> Result<EngineStream, UpstreamError> {
        self.stream
            .lock()
            .unwrap()
            .take()
            .ok_or(UpstreamError::Stopped)
    }

    async fn connect_for(&self, cause: &StartCause) -> Result<EngineStream, UpstreamError> {
        self.causes.lock().unwrap().push(cause.clone());
        self.connect().await
    }
}

#[tokio::test]
async fn the_upstream_learns_who_sent_the_request() {
    let (mut client, relay_client) = duplex(1 << 20);
    let (relay_upstream, mut dockerd) = duplex(1 << 20);
    let relay = Arc::new(Relay::new(
        CauseUpstream {
            causes: Mutex::default(),
            stream: Mutex::new(Some(Box::new(relay_upstream))),
        },
        Arc::new(PathRewriter::new(WslHostPaths::default())),
    ));
    tokio::spawn({
        let relay = relay.clone();
        async move {
            relay
                .serve_from(
                    relay_client,
                    Origin {
                        pid: Some(4321),
                        ..Origin::default()
                    },
                )
                .await;
        }
    });
    client
        .write_all(b"GET /v1.47/containers/json?all=1 HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    read_message(&mut dockerd).await;
    assert_eq!(
        *relay.upstream.causes.lock().unwrap(),
        [StartCause {
            origin: Origin {
                pid: Some(4321),
                ..Origin::default()
            },
            request: "GET /containers/json".to_owned(),
        }],
    );
}

async fn create_from(wsl_client: bool) -> (Vec<u8>, Option<Vec<u8>>) {
    let (mut client, relay_client) = duplex(1 << 20);
    let (relay_upstream, mut dockerd) = duplex(1 << 20);
    let relay = Relay::new(
        FakeUpstream(Mutex::new(Some(Box::new(relay_upstream)))),
        Arc::new(PathRewriter::new(WslHostPaths::default())),
    )
    .with_wsl_client_rewriter(Arc::new(crate::rewrite::RewriterChain::new(vec![
        Arc::new(crate::rewrite::WslClientRewriter),
        Arc::new(PathRewriter::new(WslHostPaths::default())),
    ])));
    tokio::spawn(async move {
        relay
            .serve_from(
                relay_client,
                Origin {
                    wsl_client,
                    ..Origin::default()
                },
            )
            .await;
    });
    let json = br#"{"Image":"alpine","HostConfig":{"Binds":["/home/dev/app:/app"]}}"#;
    let request = format!(
        "POST /containers/create HTTP/1.1\r\nHost: docker\r\nContent-Length: {}\r\n\r\n",
        json.len(),
    );
    client.write_all(request.as_bytes()).await.unwrap();
    client.write_all(json).await.unwrap();
    if wsl_client {
        let (head, body) = timeout(LIMIT, read_message(&mut client)).await.unwrap();
        return (head, Some(body));
    }
    let (head, _) = timeout(LIMIT, read_message(&mut dockerd)).await.unwrap();
    (head, None)
}

#[tokio::test]
async fn only_wsl_bridge_clients_get_their_private_paths_refused() {
    let (head, body) = create_from(true).await;
    assert!(
        head.starts_with(b"HTTP/1.1 400 "),
        "{}",
        String::from_utf8_lossy(&head),
    );
    let error: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("'/home/dev/app' is inside your WSL distro"),
        "{error}",
    );

    let (head, _) = create_from(false).await;
    assert!(
        head.starts_with(b"POST /containers/create "),
        "a Windows client's engine path reaches dockerd",
    );
}

#[tokio::test]
async fn isolation_policy_answers_a_privileged_exec_with_a_403() {
    let (mut client, relay_client) = duplex(1 << 20);
    let (relay_upstream, _dockerd) = duplex(1 << 20);
    let relay = Relay::new(
        FakeUpstream(Mutex::new(Some(Box::new(relay_upstream)))),
        Arc::new(crate::rewrite::RewriterChain::new(vec![
            Arc::new(PathRewriter::new(WslHostPaths::default())),
            Arc::new(crate::rewrite::IsolationRewriter(
                crate::rewrite::IsolationRules {
                    deny_privileged: true,
                    ..Default::default()
                },
            )),
        ])),
    );
    tokio::spawn(async move {
        relay.serve_from(relay_client, Origin::default()).await;
    });
    let json = br#"{"Cmd":["sh"],"Privileged":true}"#;
    let request = format!(
        "POST /v1.52/containers/app/exec HTTP/1.1\r\nHost: docker\r\nContent-Length: {}\r\n\r\n",
        json.len(),
    );
    client.write_all(request.as_bytes()).await.unwrap();
    client.write_all(json).await.unwrap();
    let (head, body) = timeout(LIMIT, read_message(&mut client)).await.unwrap();
    assert!(
        head.starts_with(b"HTTP/1.1 403 "),
        "{}",
        String::from_utf8_lossy(&head),
    );
    let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("Privileged mode is turned off by your administrator's Wisp policy"),
        "{error}",
    );
}
