//! MCP owns stdout. The client supplies stdin and closes it to end the session.
use crate::session::Session;
use anyhow::{Context, ensure};
use std::process::Command;
use wisp_core::catalog::Catalog;

/// The image's own user runs the server: published MCP images keep it where only that user
/// can execute it (GH-237). Isolation comes from the dropped capabilities, no new privileges,
/// no network or mounts, a read-only root and a small non-executable `/tmp`.
fn arguments(image: &str) -> [&str; 16] {
    [
        "--host",
        "npipe:////./pipe/wisp_engine",
        "run",
        "--rm",
        "--interactive",
        "--pull=never",
        "--network=none",
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--pids-limit=64",
        "--memory=512m",
        "--cpus=1",
        "--tmpfs=/tmp:rw,noexec,nosuid,nodev,size=64m",
        "--init",
        image,
    ]
}

pub fn run(session: &Session, id: &str, image: &str) -> anyhow::Result<u8> {
    ensure!(
        !wisp_core::policy::current().disable_tools,
        "Your administrator has turned off Tools, including MCP servers, on this computer.",
    );
    ensure!(
        cfg!(windows) && session.docker_pipe == wisp_ipc::DEFAULT_DOCKER_PIPE,
        "MCP requires the standard Wisp Windows pipe.",
    );
    let server = Catalog::new(&session.paths.data_dir).server(id, image)?;
    let docker = session.paths.bin_dir().join("docker.exe");
    ensure!(docker.is_file(), "Cannot find Wisp's installed Docker CLI.");
    let status = Command::new(docker)
        .env_remove("DOCKER_CONTEXT")
        .env_remove("DOCKER_HOST")
        .env_remove("DOCKER_TLS_VERIFY")
        .env_remove("DOCKER_TLS")
        .env_remove("DOCKER_CERT_PATH")
        .args(arguments(&server.content))
        .status()
        .context("start local MCP server")?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1))
}

#[test]
fn launch_cannot_pull_mount_or_select_another_endpoint() {
    let args = arguments("image");
    assert_eq!(args[1], "npipe:////./pipe/wisp_engine");
    assert_eq!(args.last(), Some(&"image"));
    for required in [
        "--pull=never",
        "--read-only",
        "--network=none",
        "--rm",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--tmpfs=/tmp:rw,noexec,nosuid,nodev,size=64m",
    ] {
        assert!(args.contains(&required));
    }
    assert!(
        !args
            .iter()
            .any(|a| a.starts_with("--cap-add") || a.starts_with("--privileged")),
    );
    assert!(
        !args
            .iter()
            .any(|a| a.starts_with("--mount") || a.starts_with("--volume")),
    );
}

/// GH-237 against a real engine: an MCP server image answers a client under the exact launch
/// flags. `WISP_TEST_ENGINE_PIPE` names a disposable engine holding `WISP_TEST_MCP_IMAGE`.
#[test]
#[ignore = "requires a disposable Wisp engine with an MCP server image"]
fn live_mcp_server_answers_a_client_under_the_launch_flags() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::time::Duration;

    let pipe = std::env::var("WISP_TEST_ENGINE_PIPE").unwrap();
    assert!(pipe.starts_with("wisp-test-"));
    let dist = std::path::PathBuf::from(std::env::var_os("WISP_TEST_DIST").unwrap());
    let image = std::env::var("WISP_TEST_MCP_IMAGE").unwrap();
    let host = format!("npipe:////./pipe/{pipe}");
    let mut args = arguments(&image).to_vec();
    args[1] = &host;
    let config = tempfile::tempdir().unwrap();
    let mut child = Command::new(dist.join("bin/docker.exe"))
        .env("DOCKER_CONFIG", config.path())
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let (lines, replies) = std::sync::mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let ask = |input: &mut std::process::ChildStdin, message: &str, id: Option<u64>| {
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
        let id = id?;
        loop {
            let line = replies.recv_timeout(Duration::from_secs(120)).unwrap();
            let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return Some(reply);
            }
        }
    };
    let hello = ask(
        &mut input,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"wisp-test","version":"0"}}}"#,
        Some(1),
    )
    .unwrap();
    assert!(hello["result"]["serverInfo"]["name"].is_string(), "{hello}");
    ask(
        &mut input,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        None,
    );
    let tools = ask(
        &mut input,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        Some(2),
    )
    .unwrap();
    let listed = tools["result"]["tools"].as_array().unwrap();
    assert!(!listed.is_empty(), "{tools}");
    println!(
        "MCP server {} offers {} tools",
        hello["result"]["serverInfo"]["name"],
        listed.len(),
    );
    drop(input);
    assert!(child.wait().unwrap().code().is_some());
}
