use std::{fs, time::Duration};

use tokio::{io::duplex, time::timeout};

use super::*;

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|s| s.to_string()).collect()
}

#[test]
fn stream_requires_an_explicit_destination_and_matching_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("input");
    let file = file.to_str().unwrap();
    for invalid in [
        &["--", "exec", "app", "date"][..],
        &["--count", "--", "exec", "-i", "app", "cat"],
        &["--count", "--input", file, "--", "exec", "app", "cat"],
        &[
            "--count", "--input", file, "--", "exec", "-it", "app", "cat",
        ],
        &["--count", "--output", file, "--", "exec", "app", "date"],
        &["--output", "relative", "--", "exec", "app", "date"],
        &["--count", "--", "run", "img", "date"],
        &[
            "--count",
            "--",
            "run",
            "--rm",
            "--pull=missing",
            "img",
            "true",
        ],
        &[
            "--count", "--", "run", "--rm", "--pull", "missing", "img", "true",
        ],
        &["--count", "--", "create", "img", "true"],
    ] {
        assert!(parse(&args(invalid)).is_err(), "{invalid:?}");
    }
    assert!(parse(&args(&["--count", "--", "run", "--rm", "img", "true"])).is_ok());
    assert!(
        parse(&args(&[
            "--count",
            "--",
            "run",
            "--rm",
            "--pull=never",
            "img",
            "echo",
            "--pull=missing",
        ]))
        .is_ok(),
    );
    assert!(
        parse(&args(&[
            "--input", file, "--output", file, "--", "exec", "-i", "app", "cat",
        ]))
        .is_ok(),
    );
}

#[tokio::test]
async fn unsupported_pull_is_rejected_before_creating_a_file_or_contacting_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("unopened");
    let command = args(&[
        "--output",
        output.to_str().unwrap(),
        "--",
        "run",
        "--rm",
        "--pull=missing",
        "absent",
        "true",
    ]);
    let engine = Engine::fixture(vec![]);
    let error = execute(&engine, &command).await.unwrap_err();
    assert!(error.to_string().contains("local"));
    assert!(!output.exists());
}

#[tokio::test]
async fn existing_outputs_are_never_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("source");
    fs::write(&file, b"sentinel").unwrap();
    let plan = Plan {
        input: Some(&file),
        output: Some(&file),
    };
    assert!(Transfer::open(plan).await.is_err());
    assert_eq!(fs::read(&file).unwrap(), b"sentinel");
}

#[tokio::test]
async fn upload_interleaves_with_large_binary_frames_and_returns_the_real_count() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input");
    let output = dir.path().join("output");
    let data: Vec<u8> = (0..=255).cycle().take(CHUNK + 4097).collect();
    fs::write(&input, &data).unwrap();
    let transfer = Transfer::open(Plan {
        input: Some(&input),
        output: Some(&output),
    })
    .await
    .unwrap();
    let (pipe, mut server) = duplex(4096);
    let send = async {
        server.write_all(&[1, 0, 0, 0]).await.unwrap();
        server
            .write_all(&(data.len() as u32).to_be_bytes())
            .await
            .unwrap();
        server.write_all(&data).await.unwrap();
        let mut received = Vec::new();
        server.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, data);
        server
            .write_all(b"\x02\0\0\0\0\0\0\x02\0\xff")
            .await
            .unwrap();
        server.shutdown().await.unwrap();
    };
    let got = timeout(Duration::from_secs(5), async {
        tokio::join!(send, transfer.exchange(pipe, Output::default())).1
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(fs::read(&output).unwrap(), data);
    assert_eq!(got.stderr, [0, 255]);
    let counts = serde_json::from_slice::<serde_json::Value>(&got.stdout).unwrap();
    assert_eq!(counts["stdin"], data.len());
    assert_eq!(counts["stdout"], data.len());
    assert_eq!(counts["stderr"], 2);
}

#[tokio::test]
async fn counting_consumes_only_the_current_frame_from_a_shared_buffer() {
    let frames = b"\x01\0\0\0\0\0\0\x02ab\x02\0\0\0\0\0\0\x01!\x01\0\0\0\0\0\0\x03cde";
    let mut errors = Vec::new();
    let count = receive(&frames[..], None, &mut errors).await.unwrap();
    assert_eq!(count, 5);
    assert_eq!(errors, b"!");
}

#[tokio::test]
async fn count_only_drains_split_headers_and_includes_existing_warnings() {
    let length = CHUNK - 10;
    let mut frames = vec![1, 0, 0, 0];
    frames.extend((length as u32).to_be_bytes());
    frames.resize(8 + length, 0xff);
    // Two bytes of the stderr header fit before the read buffer boundary.
    frames.extend_from_slice(b"\x02\0\0\0\0\0\0\x02\0\xff");
    frames.extend_from_slice(b"\x01\0\0\0\0\0\0\x03abc");
    let result = Output {
        stderr: b"warn".to_vec(),
        ..Output::default()
    };
    let stream = tokio::io::join(&frames[..], tokio::io::sink());
    let got = Transfer::open(Plan::default())
        .await
        .unwrap()
        .exchange(stream, result)
        .await
        .unwrap();
    assert_eq!(got.stderr, b"warn\0\xff");
    let counts = serde_json::from_slice::<serde_json::Value>(&got.stdout).unwrap();
    assert_eq!(counts["stdin"], 0);
    assert_eq!(counts["stdout"], length + 3);
    assert_eq!(counts["stderr"], 6);
}

#[tokio::test]
async fn discard_counts_real_bytes_and_never_accepts_truncation_or_huge_lengths() {
    let valid = b"\x01\0\0\0\0\0\0\x03abc";
    let count = receive(&valid[..], None, &mut vec![]).await.unwrap();
    assert_eq!(count, 3);
    for invalid in [
        &valid[..valid.len() - 1],
        b"\x01\0\0\0\xff\xff\xff\xff",
        b"\x02\0\0\0\xff\xff\xff\xff",
        b"\x03\0\0\0\0\0\0\x03err",
    ] {
        assert!(receive(invalid, None, &mut vec![]).await.is_err());
    }
}
