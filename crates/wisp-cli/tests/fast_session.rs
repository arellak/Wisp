//! The stdio client never needs Docker or WSL to reject a malformed task.
#![allow(clippy::unwrap_used)]

use std::{
    io::Write,
    process::{Command, Stdio},
};

fn resident(dir: &tempfile::TempDir) -> Command {
    let profile = format!("wisp-test-fast-{:032x}", std::process::id());
    let marker = serde_json::json!({
        "root": dir.path(),
        "id": profile.strip_prefix("wisp-test-fast-").unwrap(),
        "egress": false,
    });
    std::fs::write(dir.path().join("fast-profile.json"), marker.to_string()).unwrap();
    std::fs::create_dir(dir.path().join("config")).unwrap();
    std::fs::write(dir.path().join("config/config.toml"), "").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_wisp"));
    command
        .env("WISP_HOME", dir.path())
        .env("WISP_RESOURCES", dir.path())
        .env_remove("WISP_FAST_EGRESS")
        .env("WISP_DISTRO", &profile)
        .env("WISP_IPC_ENDPOINT", format!("{profile}-control"))
        .env("WISP_DOCKER_PIPE", format!("{profile}-docker"))
        .args(["fast", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
fn service_keeps_request_boundaries_and_never_forwards_a_task_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = resident(&dir).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"[\"task\",\"run\",\"alpine\"]\n[\"pipe\",\"6\",\"exec\",\"-it\",\"app\",\"cat\"]\n\xff\0\r\n[][\"stream\",\"--count\",\"--\",\"ps\"]\n[\"compose\",\"version\"]\n",
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let replies: Vec<serde_json::Value> = output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty())
        .map(|s| serde_json::from_slice(s).unwrap())
        .collect();
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0]["fallback"], false);
    assert_eq!(replies[0]["code"], 125);
    assert_eq!(replies[1]["fallback"], false);
    assert_eq!(replies[1]["code"], 125);
    assert_eq!(replies[2]["fallback"], false);
    assert_eq!(replies[2]["code"], 125);
    assert_eq!(replies[3]["fallback"], true);
}

#[test]
fn shell_fallback_validates_launch_without_running_docker_or_echoing_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let program = std::path::absolute(dir.path().join("bin/docker.exe")).unwrap();
    let config = dir.path().join("docker");
    std::fs::create_dir(dir.path().join("bin")).unwrap();
    std::fs::write(&program, "not an executable").unwrap();
    std::fs::create_dir(&config).unwrap();
    let settings = serde_json::json!({
        "cliPluginsExtraDirs": [dir.path().join("cli-plugins")],
        "auths": {"fixture": {"auth": "SENTINEL_KEY"}},
    });
    std::fs::write(config.join("config.json"), settings.to_string()).unwrap();
    let mut child = resident(&dir)
        .env("DOCKER_CONFIG", dir.path().join("unrelated"))
        .arg("--shell")
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(
        b"[\"forward\",\"compose\",\"SENTINEL_ARG\"]\n[\"compose\",\"version\"]\n[\"forward\",\"--context\",\"other\",\"ps\"]\n",
    ).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let text = std::str::from_utf8(&output.stdout).unwrap();
    assert!(!text.contains("SENTINEL"));
    let results: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(results.len(), 3);
    for reply in &results[..2] {
        assert_eq!(reply["fallback"], true);
        assert_eq!(reply["launch"]["program"], serde_json::json!(program));
        assert_eq!(reply["launch"]["config"], serde_json::json!(config));
        assert_eq!(
            reply["launch"]["host"],
            format!(
                "npipe:////./pipe/wisp-test-fast-{:032x}-docker",
                std::process::id(),
            ),
        );
    }
    assert_eq!(results[2]["fallback"], false);
    assert_eq!(results[2]["code"], 125);
    assert!(results[2].get("launch").is_none());
}
