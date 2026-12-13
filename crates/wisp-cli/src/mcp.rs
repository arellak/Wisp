//! MCP owns stdout. The client supplies stdin and closes it to end the session.
use crate::session::Session;
use anyhow::{Context, ensure};
use std::process::Command;
use wisp_core::catalog::Catalog;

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
        "--user=65534:65534",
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
    ] {
        assert!(args.contains(&required));
    }
    assert!(
        !args
            .iter()
            .any(|a| a.starts_with("--mount") || a.starts_with("--volume")),
    );
}
