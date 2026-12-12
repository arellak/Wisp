//! Opt-in private registry test. Uses only synthetic credentials and a disposable engine.
#![allow(clippy::unwrap_used)]

use super::*;
use slint::platform::{
    Platform, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};
use wisp_core::Paths;

struct Headless;
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

struct Cleanup {
    armed: bool,
    helper: PathBuf,
    registry: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut child) = Command::new(&self.helper)
            .arg("erase")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut input) = child.stdin.take() {
                let _ = input.write_all(self.registry.as_bytes());
            }
            if child.wait().is_ok_and(|status| status.success()) {
                return;
            }
        }
        eprintln!(
            "Check cleanup of the disposable wincred entry for {}",
            self.registry,
        );
    }
}

#[tokio::test]
#[ignore = "requires a disposable Wisp registry fixture and the bundled Windows CLI"]
async fn gui_login_allows_private_cli_pull_until_logout() {
    let pipe = std::env::var("WISP_TEST_REGISTRY_PIPE").unwrap();
    let suffix = pipe.strip_prefix("wisp-test-registry-").unwrap();
    assert!(!suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    let port: u16 = std::env::var("WISP_TEST_REGISTRY_PORT")
        .unwrap()
        .parse()
        .unwrap();
    assert!(port >= 49152);
    let registry = format!("127.0.0.1:{port}");
    let tag = format!("{registry}/wisp-fixture:test");
    let dist = PathBuf::from(std::env::var_os("WISP_TEST_DIST").unwrap());
    assert!(dist.is_absolute());
    let bin = dist.join("bin");
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::under(temp.path().join("home"), dist);
    let config = temp.path().join("docker");
    std::fs::create_dir(&config).unwrap();
    let client = Client::for_test(&paths, &pipe, config.clone()).unwrap();
    let cli = |args: &[&str]| {
        Command::new(bin.join("docker.exe"))
            .current_dir(&bin)
            .env("PATH", &bin)
            .env("DOCKER_CONFIG", &config)
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_AUTH_CONFIG")
            .args(["--host", &format!("npipe:////./pipe/{pipe}")])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    let (before, _) = client.apply(Request::Refresh).await.unwrap();
    assert!(
        !before.iter().any(|entry| entry.name == registry),
        "choose an unused registry port",
    );
    let mut cleanup = Cleanup {
        armed: true,
        helper: bin.join("docker-credential-wincred.exe"),
        registry: registry.clone(),
    };
    slint::platform::set_platform(Box::new(Headless)).unwrap();
    let app = AppWindow::new().unwrap();
    let mut jobs = bind(&app);
    let state = app.global::<RegistryState>();
    let token = "wisp-test-fixture-only";
    state.invoke_login(registry.clone().into(), "wisp-test".into(), token.into());
    assert!(state.get_busy());
    let Work::Account(login) = jobs.try_recv().unwrap().request else {
        panic!("expected login");
    };
    let (rows, message) = client.apply(login).await.unwrap();
    assert!(rows.iter().any(|row| row.managed && row.name == registry));
    assert!(!message.contains(token));
    let bytes = std::fs::read(config.join("config.json")).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["credHelpers"][&registry], "wincred");
    assert!(saved.get("auths").is_none());
    assert!(!String::from_utf8_lossy(&bytes).contains(token));

    state.set_busy(false);
    let inspect = cli(&["image", "inspect", "--format", "{{.Id}}", &tag]);
    assert!(inspect.status.success());
    let local_id = String::from_utf8(inspect.stdout).unwrap();
    state.invoke_publish(tag.clone().into(), local_id.trim().into());
    assert!(state.get_publishing());
    let Work::Publish {
        reference,
        id,
        cancel,
    } = jobs.try_recv().unwrap().request
    else {
        panic!("expected push");
    };
    assert_eq!(reference, tag);
    let mut progress = Vec::new();
    client
        .publish(&reference, &id, cancel, |n| progress.push(n))
        .await
        .unwrap();
    assert_eq!(progress.first(), Some(&0));
    state.set_publishing(false);
    assert!(cli(&["image", "rm", &tag]).status.success());
    assert!(cli(&["pull", &tag]).status.success());

    state.set_busy(false);
    state.invoke_logout(registry.clone().into());
    let Work::Account(logout) = jobs.try_recv().unwrap().request else {
        panic!("expected logout");
    };
    let (rows, _) = client.apply(logout).await.unwrap();
    assert!(!rows.iter().any(|row| row.managed && row.name == registry));
    cleanup.armed = false;
    let denied = cli(&["pull", &tag]);
    assert!(!denied.status.success());
    let error = String::from_utf8_lossy(&denied.stderr).to_ascii_lowercase();
    assert!(
        error.contains("unauthorized")
            || error.contains("authentication required")
            || error.contains("no basic auth credentials"),
    );
    assert!(!error.contains(token));
}
