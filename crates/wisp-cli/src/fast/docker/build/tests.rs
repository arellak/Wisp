use std::fs;

use http_body_util::BodyExt;
use serde_json::json;
use tokio::io::{AsyncWriteExt, BufReader, duplex};
use wisp_engine::relay::http::{parse_request, read_body, read_head};

use super::*;
use crate::fast::docker::LIMIT;

const IMAGE: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn complete() -> String {
    format!(
        "{}\n{}\n",
        json!({"id": "moby.buildkit.trace", "aux": "AQI="}),
        json!({"id": "moby.image.id", "aux": {"ID": IMAGE}}),
    )
}

fn result(body: &[u8]) -> Result<Output> {
    let mut replies = Replies::default();
    for chunk in body.chunks(7) {
        replies.push(chunk)?;
    }
    replies.finish()
}

fn tar(size: usize) -> Vec<u8> {
    // A fake upstream checks the HTTP envelope, leaving extraction to BuildKit.
    let mut context = vec![0_u8; size];
    context[257..263].copy_from_slice(b"ustar\0");
    context[512..525].copy_from_slice(b"FROM scratch\n");
    for (i, byte) in context[1024..size - 1024].iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    context
}

#[test]
fn cache_pull_and_run_network_settings_are_independent() {
    for (flags, suffix) in [
        (&[][..], ""),
        (&["--no-cache"], "&nocache=1"),
        (&["--pull"], "&pull=1"),
        (&["--network=none"], "&networkmode=none"),
        (&["--network", "none"], "&networkmode=none"),
        (
            &["--network", "none", "--pull", "--no-cache"],
            "&nocache=1&pull=1&networkmode=none",
        ),
    ] {
        let args: Vec<_> = flags
            .iter()
            .copied()
            .chain(["example:dev", "context with spaces.tar"])
            .map(str::to_owned)
            .collect();
        let (target, path) = Target::parse(&args).unwrap();
        assert_eq!(
            target.path(),
            format!("/build?version=2&t=example:dev{suffix}"),
        );
        assert_eq!(path, "context with spaces.tar");
    }
}

#[test]
fn reject_ambiguous_or_untrusted_archive_options_before_opening_a_file() {
    for words in [
        &["--no-cache", "--no-cache", "demo", "file"][..],
        &["--pull", "--pull", "demo", "file"],
        &["--network", "none", "--network=none", "demo", "file"],
        &["--network=host", "demo", "file"],
        &["--network", "host", "demo", "file"],
        &["--network", "demo", "file"],
        &["--no-cache", "file"],
        &["--pull=false", "demo", "file"],
        &["demo", "--no-cache", "file"],
        &["--no-cache", "demo&pull=1", "file"],
        &["demo@sha256:0123", "file"],
        &["demo", ""],
    ] {
        let args: Vec<String> = words.iter().map(|s| (*s).to_owned()).collect();
        assert!(Target::parse(&args).is_err(), "{words:?}");
    }
}

#[test]
fn limits_each_record_and_the_total_without_allocating_the_entire_progress_history() {
    let mut replies = Replies {
        total: MAX_PROGRESS - 1,
        ..Replies::default()
    };
    assert!(replies.push(b"{}").is_err());
    let mut replies = Replies::default();
    let frame = [b'x'; 4096];
    for _ in 0..LIMIT / frame.len() {
        replies.push(&frame).unwrap();
    }
    assert!(replies.push(b"x").is_err());
}

#[test]
fn propagates_daemon_errors_even_after_a_valid_image_id() {
    let error = json!({"errorDetail": {"message": "step failed"}});
    let reply = format!("{}{error}\n", complete());
    assert!(
        result(reply.as_bytes())
            .unwrap_err()
            .to_string()
            .contains("step failed"),
    );
}

#[test]
fn acknowledges_only_a_complete_and_successful_buildkit_export() {
    let output = result(complete().as_bytes()).unwrap();
    assert_eq!(output.stdout, format!("{IMAGE}\n").as_bytes());
    assert_eq!(output.code, 0);
    for stream in [
        String::new(),
        r#"{"stream":"Successfully built deadbeef"}"#.into(),
        r#"{"id":"moby.image.id","aux":{"ID":"sha256:abcd"}}"#.into(),
        format!("{}{}", complete(), complete()),
        format!(
            "{}{}",
            complete(),
            r#"{"errorDetail":{"message":"failed"}}"#,
        ),
        format!("{}{}", complete(), r#"{"error":"failed"}"#),
        format!("{}{{", complete()),
    ] {
        assert!(result(stream.as_bytes()).is_err(), "{stream}");
    }
}

#[tokio::test]
async fn explicit_archive_errors_do_not_request_docker_cli_fallback() {
    let client = super::super::Client {
        engine: Engine::fixture(Vec::new()),
    };
    for args in [
        vec!["build-archive".into()],
        vec!["build-archive".into(), "demo".into(), ".".into()],
        vec!["build-archive".into(), "a&version=1".into(), ".".into()],
    ] {
        assert!(client.execute(&args).await.is_err());
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.tar");
    fs::write(&path, [0; 2048]).unwrap();
    assert!(Archive::open(&path).is_err());
    for size in [2048, CHUNK + 512] {
        let mut invalid = tar(size);
        invalid[size - 1] = 1;
        fs::write(&path, invalid).unwrap();
        assert!(Archive::open(&path).is_err());
    }
    fs::write(&path, [0; 513]).unwrap();
    assert!(Archive::open(&path).is_err());
}

#[test]
fn small_archives_are_ready_without_another_file_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.tar");
    for size in [2048, CHUNK] {
        let context = tar(size);
        fs::write(&path, &context).unwrap();
        let mut body = Archive::open(&path).unwrap();
        let mut cx = TaskContext::from_waker(std::task::Waker::noop());
        let Poll::Ready(Some(Ok(frame))) = Pin::new(&mut body).poll_frame(&mut cx) else {
            panic!("expected the entire validated context immediately");
        };
        assert_eq!(frame.into_data().unwrap(), context);
        assert_eq!(body.size_hint().exact(), Some(0));
        assert!(body.is_end_stream());
    }
}

#[tokio::test]
async fn directory_snapshot_is_uploaded_in_bounded_frames_without_copying() {
    let bytes = Bytes::from(tar(CHUNK * 2 + 512));
    let mut body = Archive {
        remaining: bytes.len() as u64,
        first: Some(bytes.clone()),
        chunks: None,
    };
    let mut sent = 0;
    for len in [CHUNK, CHUNK, 512] {
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(frame.len(), len);
        assert_eq!(frame.as_ptr(), bytes[sent..].as_ptr());
        sent += len;
        assert_eq!(body.content_length(), (bytes.len() - sent) as u64);
    }
    assert!(body.frame().await.is_none());
}

#[tokio::test]
async fn reader_reports_truncation_and_stops_when_the_upload_is_dropped() {
    let (send, mut receive) = mpsc::channel(1);
    let reader = tokio::task::spawn_blocking(move || read_chunks(io::empty(), 512, send));
    let error = receive.recv().await.unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    reader.await.unwrap();

    let (send, mut receive) = mpsc::channel(1);
    let reader = tokio::task::spawn_blocking(move || {
        let mut input = io::repeat(1).take(MAX_ARCHIVE);
        read_chunks(&mut input, MAX_ARCHIVE, send);
        MAX_ARCHIVE - input.limit()
    });
    assert_eq!(receive.recv().await.unwrap().unwrap().len(), CHUNK);
    drop(receive);
    // At most the consumed chunk, the queued one and the one being read.
    assert!(reader.await.unwrap() <= 3 * CHUNK as u64);
}

#[tokio::test]
async fn upload_uses_bounded_frames_and_detects_a_short_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.tar");
    fs::write(&path, tar(CHUNK * 2)).unwrap();
    let mut body = Archive::open(&path).unwrap();
    assert_eq!(body.content_length(), 2 * CHUNK as u64);
    // Model a file ending early without relying on OS file sharing flags.
    body.remaining += 512;
    let mut bytes = 0;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                let part = frame.into_data().unwrap();
                assert!(part.len() <= CHUNK);
                bytes += part.len();
            }
            Err(error) => {
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
                assert_eq!(bytes, CHUNK * 2);
                return;
            }
        }
    }
    panic!("a short upload must fail");
}

#[tokio::test]
async fn uploads_exact_context_and_requests_buildkit_with_explicit_tag() {
    upload(&[], "/v1.52/build?version=2&t=local/test:warm").await;
    upload(
        &["--no-cache", "--network=none"],
        "/v1.52/build?version=2&t=local/test:warm&nocache=1&networkmode=none",
    )
    .await;
}

async fn upload(options: &[&str], expected: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.tar");
    let context = tar(CHUNK * 2 + 512);
    fs::write(&path, &context).unwrap();
    let (client, peer) = duplex(1024);
    let server = tokio::spawn(async move {
        let mut peer = BufReader::new(peer);
        let raw = read_head(&mut peer).await.unwrap().unwrap();
        let head = parse_request(&raw).unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.target, expected);
        assert_eq!(
            head.framing().unwrap(),
            wisp_engine::relay::http::Framing::Length(context.len() as u64),
        );
        assert!(head.headers.iter().any(|header| {
            header.name.eq_ignore_ascii_case("content-type") && header.value == "application/x-tar"
        }));
        let body = read_body(head.framing().unwrap(), &mut peer, LIMIT)
            .await
            .unwrap();
        assert_eq!(body, context);
        let result = complete();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{result}",
            result.len(),
        );
        peer.get_mut().write_all(response.as_bytes()).await.unwrap();
    });
    let args: Vec<_> = options
        .iter()
        .copied()
        .chain(["local/test:warm", path.to_str().unwrap()])
        .map(str::to_owned)
        .collect();
    let output = archive(&Engine::fixture(vec![client]), &args)
        .await
        .unwrap();
    server.await.unwrap();
    assert_eq!(output.stdout, format!("{IMAGE}\n").as_bytes());
}
