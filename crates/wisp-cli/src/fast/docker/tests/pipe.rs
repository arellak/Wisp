use std::time::Duration;

use tokio::{io::AsyncReadExt, time::timeout};

use super::*;

const DEADLINE: Duration = Duration::from_secs(5);

#[tokio::test]
async fn pipe_rejects_tty_and_ambiguous_commands_without_opening_a_pipe() {
    for argv in [
        &["exec", "-it", "app", "cat"][..],
        &["exec", "-i", "bad?name", "cat"],
        &["exec", "-i", "app"],
        &["exec", "app", "-i"],
        &["run", "-i", "img"],
        &["run", "--rm", "-i", "--pull=always", "img"],
        &["run", "--rm", "-i", "--pull=missing", "img"],
        &["run", "--rm", "-it", "img"],
        &["run", "--rm", "img", "-i"],
        &["create", "--rm", "-i", "img"],
        &["stop", "app"],
    ] {
        let (witness, mut peer) = duplex(8192);
        let client = fixture(vec![witness]);
        let error = timeout(DEADLINE, client.pipe(&args(argv), b"secret"))
            .await
            .unwrap()
            .unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
        drop(client);
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn pipe_output_budget_includes_stderr_and_checks_lengths_before_reading() {
    let limit = super::super::PIPE_LIMIT;
    let mut frames = frame(2, b"warning");
    frames.extend([1, 0, 0, 0]);
    frames.extend((limit as u32).to_be_bytes());
    let error = process::read_limited(&frames[..], Output::default(), limit)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("8 MiB"));
}

#[tokio::test]
async fn one_pipe_read_preserves_adjacent_binary_frames_and_empty_channels() {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::io::{AsyncRead, ReadBuf};

    struct Source<'a> {
        bytes: &'a [u8],
        reads: usize,
    }

    impl AsyncRead for Source<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            self.reads += 1;
            Pin::new(&mut self.bytes).poll_read(cx, buf)
        }
    }

    let mut frames = frame(1, b"\x00\xff");
    frames.extend(frame(2, b""));
    frames.extend(frame(1, b""));
    frames.extend(frame(2, b"\x80warning"));
    frames.extend(frame(1, b"abc"));
    let mut source = Source {
        bytes: &frames,
        reads: 0,
    };
    let output = process::read_output(&mut source, Output::default())
        .await
        .unwrap();
    assert_eq!(output.stdout, b"\x00\xffabc");
    assert_eq!(output.stderr, b"\x80warning");
    assert_eq!(source.reads, 2, "one data read followed by EOF");
}

#[tokio::test]
async fn fragmented_binary_frames_require_all_declared_bytes() {
    let mut frames = frame(1, b"abc");
    frames.extend(frame(2, b"\xff!"));
    for len in [frames.len(), frames.len() - 1, frames.len() - 3] {
        let (reader, mut writer) = duplex(1);
        let send = async {
            writer.write_all(&frames[..len]).await.unwrap();
            writer.shutdown().await.unwrap();
        };
        let read = process::read_limited(reader, Output::default(), 5);
        let (_, output) = tokio::join!(send, read);
        if len == frames.len() {
            let output = output.unwrap();
            assert_eq!(output.stdout, b"abc");
            assert_eq!(output.stderr, b"\xff!");
        } else {
            let error = output.unwrap_err().downcast::<std::io::Error>().unwrap();
            assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        }
    }
}

#[tokio::test]
async fn pipe_exec_reads_before_finishing_writes_then_drains_both_channels_after_eof() {
    let (create, created) = exchange(
        "POST",
        "/containers/app/exec",
        json_response(201, json!({"Id":ID})),
    );
    let (start, server) = duplex(1024);
    let echo = tokio::spawn(async move {
        let mut peer = BufReader::new(server);
        let payload = request(&mut peer, "POST", &format!("/exec/{ID}/start")).await;
        assert_eq!(payload["Tty"], false);
        peer.get_mut().write_all(&upgrade()).await.unwrap();
        // Both directions exceed the duplex buffer, catching a sequential copy.
        peer.get_mut()
            .write_all(&frame(2, &[2; 8192]))
            .await
            .unwrap();
        let mut input = Vec::new();
        peer.read_to_end(&mut input).await.unwrap();
        peer.get_mut().write_all(&frame(1, &input)).await.unwrap();
    });
    let (inspect, inspected) = exchange(
        "GET",
        format!("/exec/{ID}/json"),
        json_response(200, json!({"Running":false,"ExitCode":23})),
    );
    let input: Vec<u8> = (0..=255).cycle().take(262_144).collect();
    let output = timeout(
        DEADLINE,
        fixture(vec![create, start, inspect])
            .pipe(&args(&["exec", "-i", "app", "cat", "-it"]), &input),
    )
    .await
    .unwrap()
    .unwrap();
    let payload = created.await.unwrap();
    assert_eq!(payload["AttachStdin"], true);
    assert_eq!(payload["Tty"], false);
    assert_eq!(payload["Cmd"], json!(["cat", "-it"]));
    echo.await.unwrap();
    inspected.await.unwrap();
    assert_eq!(output.stdout, input);
    assert_eq!(output.stderr, vec![2; 8192]);
    assert_eq!(output.code, 23);
}

#[tokio::test]
async fn pipe_run_attaches_stdin_even_when_empty_and_preserves_exit_status() {
    let (create, created) = exchange(
        "POST",
        "/containers/create",
        json_response(201, json!({"Id":ID})),
    );
    let (attach, server) = duplex(8192);
    let attached = tokio::spawn(async move {
        let mut peer = BufReader::new(server);
        let path = format!("/containers/{ID}/attach?stream=1&stdin=1&stdout=1&stderr=1");
        request(&mut peer, "POST", &path).await;
        peer.get_mut().write_all(&upgrade()).await.unwrap();
        assert_eq!(peer.read(&mut [0; 8]).await.unwrap(), 0);
        peer.get_mut().write_all(&frame(1, b"eof")).await.unwrap();
    });
    let (wait, waited) = exchange(
        "POST",
        format!("/containers/{ID}/wait?condition=removed"),
        json_response(200, json!({"StatusCode":17})),
    );
    let (start, started) = exchange(
        "POST",
        format!("/containers/{ID}/start"),
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
    );
    let output = timeout(
        DEADLINE,
        fixture(vec![create, attach, wait, start]).pipe(
            &args(&[
                "run",
                "--rm",
                "--pull=never",
                "--network",
                "none",
                "-i",
                "alpine",
                "cat",
            ]),
            &[],
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let payload = created.await.unwrap();
    assert_eq!(payload["AttachStdin"], true);
    assert_eq!(payload["OpenStdin"], true);
    assert_eq!(payload["StdinOnce"], true);
    assert_eq!(payload["HostConfig"]["AutoRemove"], true);
    assert_eq!(payload["Cmd"], json!(["cat"]));
    attached.await.unwrap();
    waited.await.unwrap();
    started.await.unwrap();
    assert_eq!(output.stdout, b"eof");
    assert_eq!(output.code, 17);
}

#[cfg(not(windows))]
#[tokio::test]
async fn pipe_on_other_platforms_fails_before_submitting_any_request() {
    let client = Client::new("wisp-test-fast-nonwindows").unwrap();
    let err = client
        .pipe(&args(&["exec", "-i", "app", "cat"]), b"secret")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Windows"));
    assert!(!format!("{err:#}").contains("secret"));
}

#[cfg(windows)]
#[tokio::test]
async fn the_real_message_pipe_preserves_output_after_zero_byte_close_write() {
    use wisp_ipc::docker_pipe::DockerPipeListener;

    let name = format!("wisp-test-fast-stream-{}", std::process::id());
    let mut listener = DockerPipeListener::bind(&name).unwrap();
    let engine = Engine::new(&name).unwrap();
    let actual = async {
        let stream = engine.upgrade("/test", None).await.unwrap();
        super::super::pipe::exchange(stream, Output::default(), Some(b"abc\0\xff"))
            .await
            .unwrap()
    };
    let server = async {
        let mut peer = BufReader::new(listener.accept().await.unwrap());
        let head = read_head(&mut peer).await.unwrap().unwrap();
        assert_eq!(parse_request(&head).unwrap().target, "/v1.52/test");
        peer.get_mut().write_all(&upgrade()).await.unwrap();
        let mut input = Vec::new();
        peer.read_to_end(&mut input).await.unwrap();
        assert_eq!(input, b"abc\0\xff");
        peer.get_mut()
            .write_all(&frame(1, b"received"))
            .await
            .unwrap();
    };
    let output = timeout(DEADLINE, async { tokio::join!(actual, server).0 })
        .await
        .unwrap();
    assert_eq!(output.stdout, b"received");
}
