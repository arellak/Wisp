//! A separately administered Windows engine has no WSL lifecycle or relay.
use crate::{docker_api, output::print};
use anyhow::{Context, ensure};
use std::path::Path;
use wisp_engine::context;

fn dedicated_pipe(pipe: &str, linux: &str) -> bool {
    let lower = pipe.to_ascii_lowercase();
    (1..=128).contains(&pipe.len())
        && pipe.as_bytes()[0].is_ascii_alphanumeric()
        && pipe
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
        && !pipe.ends_with('.')
        && !pipe.eq_ignore_ascii_case(linux)
        && !matches!(
            lower.as_str(),
            "wisp_engine"
                | "wisp"
                | "docker_engine"
                | "docker_engine_windows"
                | "docker_engine_linux",
        )
        && !lower.starts_with("dockerdesktop")
        && !lower.starts_with("docker-desktop")
}

fn windows_engine(os: Option<&str>, api: Option<&str>) -> bool {
    os == Some("windows")
        && api.is_some_and(|version| {
            version.split_once('.').is_some_and(|(major, minor)| {
                major == "1" && !minor.is_empty() && minor.bytes().all(|n| n.is_ascii_digit())
            })
        })
}

async fn verify(linux: &str, pipe: &str, save_to: Option<&Path>) -> anyhow::Result<()> {
    ensure!(cfg!(windows), "Windows engine access needs a Windows host.");
    ensure!(
        dedicated_pipe(pipe, linux),
        "Choose a dedicated local Windows engine pipe name. Wisp and Docker Desktop pipes are reserved.",
    );
    let stream = docker_api::open(pipe).await.context(
        "Cannot verify this engine. Check the Windows service and your pipe permissions.",
    )?;
    let response = docker_api::get(stream, "/_ping").await.map_err(|_| {
        anyhow::anyhow!("The Windows engine did not answer the Docker ping successfully.")
    })?;
    ensure!(
        response.head.status == 200
            && response.body == b"OK"
            && windows_engine(response.header("OSType"), response.header("Api-Version")),
        "This endpoint did not identify itself as a Windows Docker engine. No context was saved.",
    );
    if let Some(dir) = save_to {
        context::register_windows_context(dir, pipe)?;
    }
    Ok(())
}

fn remove_from(dir: &Path) -> anyhow::Result<bool> {
    let current = context::ConfigFile::load(dir)?;
    ensure!(
        current.config.current_context() != Some(context::WINDOWS_CONTEXT),
        "Docker currently uses wisp-windows. Switch first, for example with wisp context use, then retry.",
    );
    Ok(context::unregister_windows_context(dir)?)
}

pub fn remove() -> anyhow::Result<()> {
    let dir = context::docker_config_dir()?;
    if remove_from(&dir)? {
        print("Removed the wisp-windows context. The Windows engine itself is unchanged.\n");
    } else {
        print("There is no wisp-windows context.\n");
    }
    Ok(())
}

pub async fn run(linux: &str, pipe: &str, save: bool) -> anyhow::Result<()> {
    let dir = save.then(context::docker_config_dir).transpose()?;
    verify(linux, pipe, dir.as_deref()).await?;
    if save {
        print(
            "Verified Windows engine. Use docker --context wisp-windows ps. The active context is unchanged.\n",
        );
    } else {
        print("Verified Windows engine. Repeat with --save to create the wisp-windows context.\n");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_needs_another_current_context() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        context::register_windows_context(dir, "win-one").unwrap();
        fs::write(
            dir.join("config.json"),
            r#"{"currentContext":"wisp-windows"}"#,
        )
        .unwrap();
        assert!(remove_from(dir).is_err());
        assert!(context::meta_path(dir, "wisp-windows").exists());
        fs::write(dir.join("config.json"), r#"{"currentContext":"wisp"}"#).unwrap();
        assert!(remove_from(dir).unwrap());
        assert!(!remove_from(dir).unwrap());
    }

    #[test]
    fn only_dedicated_local_pipes_are_probed() {
        assert!(dedicated_pipe("team-windows_1", "test-linux"));
        for bad in [
            "",
            "test-LINUX",
            "Wisp_Engine",
            "docker_engine",
            "dockerDesktopWindowsEngine",
            "docker_engine_windows",
            "foo.",
            "../another",
            r"\\remote\pipe\name",
            "tcp://host:2375",
        ] {
            assert!(!dedicated_pipe(bad, "test-linux"));
        }
    }

    #[test]
    fn requires_both_windows_and_a_docker_api_version() {
        assert!(windows_engine(Some("windows"), Some("1.52")));
        assert!(!windows_engine(Some("linux"), Some("1.52")));
        assert!(!windows_engine(None, Some("1.52")));
        assert!(!windows_engine(Some("windows"), None));
        assert!(!windows_engine(Some("windows"), Some("1.")));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn only_a_complete_windows_ping_can_register_the_external_context() {
        use std::{fs, time::Duration};
        use tokio::io::{AsyncWriteExt, BufReader};
        use wisp_ipc::docker_pipe::DockerPipeListener;

        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let config = dir.join("config.json");
        let selection = br#"{"currentContext":"wisp","other":true}"#;
        fs::write(&config, selection).unwrap();
        context::ensure_wisp_context(dir).unwrap();
        let linux = context::meta_path(dir, "wisp");
        let before = fs::read(&linux).unwrap();
        let windows = context::meta_path(dir, "wisp-windows");
        let name = format!("wisp-test-windows-{}", std::process::id());
        let mut listener = DockerPipeListener::bind(&name).unwrap();
        for (status, os, body, save, expected) in [
            ("204 No Content", "windows", "", true, false),
            ("200 OK", "windows", "invalid", true, false),
            ("503 Unavailable", "windows", "private details", true, false),
            ("200 OK", "linux", "OK", true, false),
            ("200 OK", "windows", "OK", false, true),
            ("200 OK", "windows", "OK", true, true),
        ] {
            let server = async {
                let mut stream = BufReader::new(listener.accept().await.unwrap());
                let request = wisp_engine::relay::http::read_head(&mut stream)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(request.starts_with(b"GET /_ping HTTP/1.1\r\n"));
                let reply = format!(
                    "HTTP/1.1 {status}\r\nOSType: {os}\r\nApi-Version: 1.52\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len(),
                );
                stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
                // Keep the Windows pipe alive until the client consumes its reply.
                stream
            };
            let (result, _server) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(verify("wisp_engine", &name, save.then_some(dir)), server)
            })
            .await
            .unwrap();
            assert_eq!(result.is_ok(), expected, "{result:?}");
            assert!(!format!("{result:?}").contains("private details"));
            assert_eq!(windows.exists(), expected && save);
            assert_eq!(fs::read(&linux).unwrap(), before);
            assert_eq!(fs::read(&config).unwrap(), selection);
        }
        let saved = fs::read(&windows).unwrap();
        let meta: context::ContextMeta = serde_json::from_slice(&saved).unwrap();
        assert_eq!(
            meta.docker_host().unwrap(),
            format!("npipe:////./pipe/{name}"),
        );
        drop(listener);
        assert!(verify("wisp_engine", &name, Some(dir)).await.is_err());
        assert_eq!(fs::read(windows).unwrap(), saved);
        assert_eq!(fs::read(config).unwrap(), selection);
    }
}
