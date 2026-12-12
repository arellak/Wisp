#![allow(clippy::unwrap_used)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn append(path: &Path, text: &str) {
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

fn wait_for(lines: &mpsc::Receiver<String>, seen: &mut Vec<String>, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !seen.iter().any(|line| line == marker) {
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(line) => seen.push(line),
            Err(_) => {
                let markers: Vec<&String> = seen
                    .iter()
                    .filter(|line| !line.contains("record "))
                    .collect();
                panic!("{marker} did not appear; the markers so far: {markers:?}");
            }
        }
    }
}

/// GH-181: marker A is written while the CLI is blocked printing the tail, C after the log
/// was truncated. Each marker appears once, in order.
#[test]
fn logs_follow_misses_no_record_at_startup_or_after_truncation() {
    let home = tempfile::tempdir().unwrap();
    let logs = home.path().join("data").join("logs");
    fs::create_dir_all(&logs).unwrap();
    let log = logs.join("wispd.2026-12-11.log");
    let records: String = (0..30_000)
        .map(|n| format!("2026-12-11T10:00:00.000001Z  INFO wispd: record {n}\n"))
        .collect();
    fs::write(&log, records).unwrap();

    let mut child = Killed(
        Command::new(env!("CARGO_BIN_EXE_wisp"))
            .args(["logs", "--tail", "0", "--follow"])
            .env("WISP_HOME", home.path())
            .env(
                "WISP_IPC_ENDPOINT",
                format!("wisp-test-cli-logs-{}", std::process::id()),
            )
            .env("NO_COLOR", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut stdout = BufReader::new(child.0.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    assert!(first.contains("record 0"), "{first}");

    append(&log, "A\n");
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines() {
            let Ok(line) = line else { return };
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    let mut seen = Vec::new();
    wait_for(&lines, &mut seen, "A");
    append(&log, "B\n");
    wait_for(&lines, &mut seen, "B");
    fs::write(&log, "C\n").unwrap();
    wait_for(&lines, &mut seen, "C");
    std::thread::sleep(Duration::from_millis(1200));
    seen.extend(lines.try_iter());

    let markers: Vec<&str> = seen
        .iter()
        .map(String::as_str)
        .filter(|line| !line.contains("record "))
        .collect();
    assert_eq!(markers, ["A", "B", "C"]);
    let records = seen.iter().filter(|line| line.contains("record ")).count();
    assert_eq!(records, 29_999, "the tail is printed once");
}
