//! Fake Docker Desktop and Wisp engines from wisp-migrate's tests, and the migration service
//! on its own thread, as the app runs it.

#![allow(dead_code, clippy::unwrap_used)]

#[path = "../../../wisp-migrate/tests/support/mod.rs"]
pub mod support;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use support::{EngineState, FakeContainer, FakeFile, FakeImage, FakeMount, FakeVolume};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use wisp_core::{Config, Paths};
use wisp_gui::services::migration::{
    MigrationCommand, MigrationOptions, MigrationUpdate, SettingsError, WispConfig, run,
};
use wisp_ipc::ClientError;
use wisp_migrate::{Host, desktop::DesktopDirs, stall::STALL_TIMEOUT};
use wisp_platform::wsl::DistroName;

pub const ANONYMOUS: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WAIT: Duration = Duration::from_secs(60);

pub fn pgdata() -> FakeVolume {
    FakeVolume::new("pgdata", "2026-11-01T00:00:00Z")
        .with_file("", FakeFile::dir(0o700, 999))
        .with_file("PG_VERSION", FakeFile::file(0o600, 999, b"16\n"))
        .with_file("base/1", FakeFile::file(0o600, 999, &[7; 3000]))
}

/// Docker Desktop with a tagged, a dangling and a Docker Desktop image, a named, an
/// anonymous and an in-use volume, a running container and a stopped compose service.
pub fn desktop() -> EngineState {
    let mut state = EngineState::new("DESKTOP");
    state.images = vec![
        FakeImage::new('1', &["alpine:3.21"], 8_000_000),
        FakeImage::new('2', &[], 3_000_000),
        FakeImage::new('3', &["docker/desktop-kubernetes:v1"], 50_000_000),
    ];
    state.volumes = vec![
        pgdata(),
        FakeVolume::new(ANONYMOUS, "2026-11-02T00:00:00Z")
            .with_file("cache.bin", FakeFile::file(0o644, 0, b"anon")),
        FakeVolume::new("cache", "2026-11-03T00:00:00Z"),
    ];
    state.containers = vec![
        FakeContainer {
            id: "c1".repeat(32),
            name: "web".to_owned(),
            image: "alpine:3.21".to_owned(),
            labels: BTreeMap::new(),
            mounts: vec![FakeMount {
                volume: "cache".to_owned(),
                target: "/cache".to_owned(),
                read_only: false,
                named: true,
            }],
            running: true,
            spec: serde_json::json!({}),
        },
        FakeContainer {
            id: "c2".repeat(32),
            name: "shop-db-1".to_owned(),
            image: "alpine:3.21".to_owned(),
            labels: BTreeMap::from([
                ("com.docker.compose.project".to_owned(), "shop".to_owned()),
                (
                    "com.docker.compose.project.working_dir".to_owned(),
                    r"C:\src\shop".to_owned(),
                ),
                (
                    "com.docker.compose.project.config_files".to_owned(),
                    r"C:\src\shop\compose.yaml".to_owned(),
                ),
            ]),
            mounts: Vec::new(),
            running: false,
            spec: serde_json::json!({}),
        },
    ];
    state
}

pub fn wisp() -> EngineState {
    let mut state = EngineState::new("WISP");
    state.operating_system = "Alpine Linux v3.21".to_owned();
    state
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Docker Desktop's files and Wisp's data and docker config, in a temporary folder.
pub struct Machine {
    pub dir: tempfile::TempDir,
}

impl Machine {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("Roaming/Docker/settings.json"),
            r#"{"wslEngineEnabled": true, "memoryMiB": 2048}"#,
        );
        write(&root.join("Local/Docker/wsl/data/ext4.vhdx"), "vhdx");
        write(
            &root.join("home/.docker/daemon.json"),
            r#"{"registry-mirrors": ["https://mirror.example"], "experimental": false}"#,
        );
        write(
            &root.join("docker-config/config.json"),
            r#"{"auths": {"ghcr.io": {}}, "credsStore": "desktop", "currentContext": "default"}"#,
        );
        Self { dir }
    }

    pub fn options(&self, source: &Host, target: &Host) -> MigrationOptions {
        let root = self.dir.path();
        MigrationOptions {
            source: source.clone(),
            target: target.clone(),
            paths: Paths::under(root.join("wisp-home"), PathBuf::new()),
            distro: DistroName::new("wisp-test-migration").unwrap(),
            desktop: DesktopDirs {
                app_data: Some(root.join("Roaming")),
                local_app_data: Some(root.join("Local")),
                program_data: None,
                program_files: None,
                home: Some(root.join("home")),
            },
            docker_config_dir: Some(root.join("docker-config")),
            stall_timeout: STALL_TIMEOUT,
            free_bytes: wisp_platform::disk::free_bytes,
        }
    }

    /// Files next to config.json, such as its backups.
    pub fn docker_config_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("docker-config"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    pub fn docker_config(&self) -> serde_json::Value {
        let text =
            std::fs::read_to_string(self.dir.path().join("docker-config/config.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    }
}

/// wispd's config; saving fails while the flag is set.
#[derive(Clone, Default)]
pub struct FakeConfig(pub Arc<Mutex<Config>>, pub Arc<AtomicBool>);

impl WispConfig for FakeConfig {
    async fn load(&self) -> Result<Config, SettingsError> {
        Ok(self.0.lock().unwrap().clone())
    }

    async fn save(&self, config: Config) -> Result<(), SettingsError> {
        if self.1.load(Ordering::Relaxed) {
            return Err(SettingsError::Ipc(ClientError::Unavailable {
                endpoint: "wisp-test-migration".to_owned(),
                source: std::io::Error::other("injected save failure"),
            }));
        }
        *self.0.lock().unwrap() = config;
        Ok(())
    }
}

/// The service on its own thread, as `services::migration::spawn` starts it.
pub struct Service {
    pub commands: Option<UnboundedSender<MigrationCommand>>,
    pub updates: mpsc::Receiver<MigrationUpdate>,
    thread: Option<JoinHandle<()>>,
}

impl Service {
    pub fn start(options: MigrationOptions, config: FakeConfig) -> Self {
        let (commands, receiver) = unbounded_channel();
        let (sender, updates) = mpsc::channel();
        let sink = Arc::new(move |update| {
            let _ = sender.send(update);
        });
        let thread = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run(options, config, receiver, sink));
        });
        Self {
            commands: Some(commands),
            updates,
            thread: Some(thread),
        }
    }

    pub fn send(&self, command: MigrationCommand) {
        self.commands.as_ref().unwrap().send(command).unwrap();
    }

    pub fn next(&self) -> MigrationUpdate {
        self.updates.recv_timeout(WAIT).unwrap()
    }

    /// Every update up to and including the first that `last` accepts.
    pub fn until(&self, last: impl Fn(&MigrationUpdate) -> bool) -> Vec<MigrationUpdate> {
        let mut updates = Vec::new();
        loop {
            let update = self.next();
            let done = last(&update);
            updates.push(update);
            if done {
                return updates;
            }
        }
    }
}

/// Waits for the service to end only if this handle holds its commands; a window bound to
/// the service keeps them, and its thread ends with the test.
impl Drop for Service {
    fn drop(&mut self) {
        if self.commands.take().is_some()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

pub fn finished(update: &MigrationUpdate) -> bool {
    matches!(
        update,
        MigrationUpdate::Finished(_) | MigrationUpdate::Failed(_) | MigrationUpdate::Cancelled,
    )
}

pub fn planned(update: &MigrationUpdate) -> bool {
    matches!(
        update,
        MigrationUpdate::Planned(_) | MigrationUpdate::Unavailable(_),
    )
}

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}
