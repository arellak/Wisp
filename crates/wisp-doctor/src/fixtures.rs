//! Hand-built facts for tests of the checks and of what the CLI and the GUI make of them.

use std::path::PathBuf;

use wisp_core::EngineState;
use wisp_engine::context::WISP_ENGINE_HOST;
use wisp_platform::{
    probe::PipeState,
    wsl::{VersionReport, WslInfo, WslVersion},
};

use crate::{
    context::{ContextReport, Source},
    docker_api::Ping,
    facts::{
        DaemonFacts, DistroFacts, DockerCliFacts, DockerConfigFacts, DockerDesktopFacts, Facts,
        PingFacts, PipeFacts, Registration,
    },
};

pub const DD_BIN: &str = r"C:\Program Files\Docker\Docker\resources\bin";
pub const WISP_BIN: &str = r"C:\Users\me\AppData\Local\Wisp\bin";

/// A machine where everything is set up for Wisp and Docker Desktop is absent.
pub fn healthy() -> Facts {
    Facts {
        wsl: Ok(WslInfo {
            version: VersionReport {
                wsl: WslVersion::parse("3.0.5.0").expect("a valid WSL version literal"),
                kernel: Some("6.18.58.1-1".to_owned()),
                windows: None,
            },
            default_version: Some(2),
            virtualization: Some(true),
        }),
        wsl_settings: Ok(wisp_platform::wsl::settings::Settings {
            summary: "memory=8GB".to_owned(),
            ..Default::default()
        }),
        inject_host_names: Some(true),
        gateway_override: false,
        default_distro: Ok(Some("Ubuntu".to_owned())),
        distro: DistroFacts {
            name: "wisp".to_owned(),
            registration: Ok(Registration::Managed {
                base_path: PathBuf::from(r"C:\Users\me\AppData\Local\Wisp\distro"),
            }),
        },
        config: Ok(Vec::new()),
        config_path: PathBuf::from(r"C:\Users\me\AppData\Roaming\Wisp\config.toml"),
        daemon: DaemonFacts::Running {
            version: "0.1.0".to_owned(),
            protocol_version: "1.0".to_owned(),
            state: Ok(EngineState::Running),
            lazy_start: Some(true),
        },
        engine_pipe: PipeFacts {
            name: "wisp_engine".to_owned(),
            state: Ok(PipeState::Served { pid: 42 }),
            server: Some("wispd.exe".to_owned()),
        },
        published_ports: Some(Default::default()),
        firewall: Some(vec![wisp_platform::firewall::FirewallProfile {
            name: "Private",
            inbound: wisp_platform::firewall::InboundPolicy::BlockByDefault,
        }]),
        disk: Ok(wisp_core::disk::DiskReport {
            host: Some(wisp_core::disk::HostDrive {
                path: PathBuf::from(r"C:\"),
                free_bytes: 90 << 30,
                total_bytes: 256 << 30,
            }),
            ..Default::default()
        }),
        bind_mounts: Some(crate::facts::BindMounts {
            threshold_mib: 512,
            large: 0,
            incomplete: false,
        }),
        ping: PingFacts::Answered(Ping {
            api_version: Some("1.52".to_owned()),
            os_type: Some("linux".to_owned()),
        }),
        context: Ok(ContextReport {
            name: "wisp".to_owned(),
            source: Source::ConfigFile,
            host: Some(WISP_ENGINE_HOST.to_owned()),
            is_wisp: true,
            wisp_context_conflict: false,
            changed_from_wisp: false,
            wisp_context_host: Some(WISP_ENGINE_HOST.to_owned()),
            config_dir: PathBuf::from(r"C:\Users\me\.docker"),
        }),
        docker_config: Ok(DockerConfigFacts {
            path: PathBuf::from(r"C:\Users\me\.docker\config.json"),
            creds_store: Some("wincred".to_owned()),
            uses_desktop_helper: false,
        }),
        default_pipe: PipeFacts {
            name: "docker_engine".to_owned(),
            state: Ok(PipeState::Absent),
            server: None,
        },
        docker_cli: DockerCliFacts {
            on_path: vec![PathBuf::from(WISP_BIN).join("docker.exe")],
            desktop_helper_on_path: false,
            wisp_dirs: vec![PathBuf::from(WISP_BIN)],
        },
        docker_desktop: DockerDesktopFacts {
            installed: None,
            running: Vec::new(),
        },
    }
}

/// The owner's machine: Docker Desktop installed side by side and running (#12).
pub fn with_docker_desktop_running() -> Facts {
    Facts {
        default_distro: Ok(Some("docker-desktop-data".to_owned())),
        context: Ok(ContextReport {
            name: "default".to_owned(),
            source: Source::ConfigFile,
            host: Some("npipe:////./pipe/docker_engine".to_owned()),
            is_wisp: false,
            wisp_context_conflict: false,
            changed_from_wisp: false,
            wisp_context_host: None,
            config_dir: PathBuf::from(r"C:\Users\me\.docker"),
        }),
        docker_config: Ok(DockerConfigFacts {
            path: PathBuf::from(r"C:\Users\me\.docker\config.json"),
            creds_store: Some("desktop".to_owned()),
            uses_desktop_helper: true,
        }),
        default_pipe: PipeFacts {
            name: "docker_engine".to_owned(),
            state: Ok(PipeState::Served { pid: 7 }),
            server: Some("com.docker.backend.exe".to_owned()),
        },
        docker_cli: DockerCliFacts {
            on_path: vec![PathBuf::from(DD_BIN).join("docker.exe")],
            desktop_helper_on_path: true,
            wisp_dirs: vec![PathBuf::from(WISP_BIN)],
        },
        docker_desktop: DockerDesktopFacts {
            installed: Some(PathBuf::from(r"C:\Program Files\Docker\Docker")),
            running: vec![
                "Docker Desktop.exe".to_owned(),
                "com.docker.backend.exe".to_owned(),
            ],
        },
        ..healthy()
    }
}
