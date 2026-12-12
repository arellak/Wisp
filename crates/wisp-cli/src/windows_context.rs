//! A separately administered Windows engine has no WSL lifecycle or relay.
use crate::{docker_api, output::print};
use anyhow::{Context, ensure};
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

pub async fn run(linux: &str, pipe: &str, save: bool) -> anyhow::Result<()> {
    ensure!(cfg!(windows), "Windows engine access needs a Windows host.");
    ensure!(
        dedicated_pipe(pipe, linux),
        "Choose a dedicated local Windows engine pipe name. Wisp and Docker Desktop pipes are reserved.",
    );
    let response = docker_api::ping(pipe).await.context(
        "Cannot verify this engine. Check the Windows service and your pipe permissions.",
    )?;
    ensure!(
        windows_engine(response.os_type.as_deref(), response.api_version.as_deref()),
        "This endpoint did not identify itself as a Windows Docker engine. No context was saved.",
    );
    if save {
        context::register_windows_context(&context::docker_config_dir()?, pipe)?;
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
}
