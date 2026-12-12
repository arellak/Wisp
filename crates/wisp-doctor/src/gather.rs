//! Probes the real machine. Everything here only reads: no distro is started, no file is
//! written, and Docker Desktop's pipe is opened and closed without a request.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use wisp_core::{Config, EngineState, HasErrorCode, Paths};
use wisp_engine::context::{self, ConfigFile};
use wisp_ipc::{Client, ClientError, Endpoint, PeerInfo};
use wisp_platform::{
    probe::{self, PipeState, ProcessEntry},
    wsl::{self, DistroName, WslError, cli},
};

use crate::{
    checks::is_docker_desktop_process,
    docker_api,
    facts::{
        DaemonFacts, DistroFacts, DockerCliFacts, DockerConfigFacts, DockerDesktopFacts, Facts,
        PingFacts, PipeFacts, Problem, Registration,
    },
};

#[cfg(windows)]
const EXE_SUFFIX: &str = ".exe";
#[cfg(not(windows))]
const EXE_SUFFIX: &str = "";
const DEFAULT_ENGINE_PIPE: &str = "docker_engine";

/// The Wisp installation to check: the CLI and the GUI point it at a test instance with their
/// hidden flags.
#[derive(Debug, Clone)]
pub struct Target {
    pub endpoint: Endpoint,
    pub docker_pipe: String,
    pub distro: DistroName,
    pub paths: Paths,
    /// The client name wispd sees in the handshake.
    pub client: &'static str,
}

impl Target {
    /// `None` when wispd is not running.
    pub async fn connect(&self) -> Result<Option<Client>, ClientError> {
        match Client::connect(&self.endpoint, PeerInfo::new(self.client)).await {
            Ok(client) => Ok(Some(client)),
            Err(ClientError::Unavailable { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

pub async fn gather(session: &Target) -> Facts {
    let install_dir = wsl::install_dir(&session.paths, &session.distro);
    let disk = install_dir
        .as_ref()
        .map_err(ToString::to_string)
        .and_then(|dir| {
            use wisp_platform::disk::DiskControl;
            let disk = wsl::WslDisk::new(session.distro.clone(), dir.clone());
            Ok(wisp_core::disk::DiskReport {
                vhdx: disk.vhdx().map_err(|e| e.to_string())?,
                host: Some(disk.host_drive().map_err(|e| e.to_string())?),
                ..Default::default()
            })
        });
    let (wsl_info, registration, daemon, firewall) = tokio::join!(
        wsl::detect(),
        async {
            let dir =
                install_dir.map_err(|e| Problem::new(wisp_core::ErrorCode::Io, e.to_string()))?;
            registration(&session.distro, &dir).await
        },
        daemon(session),
        tokio::task::spawn_blocking(wisp_platform::firewall::active_profiles),
    );
    let processes: HashMap<u32, String> = probe::processes()
        .unwrap_or_default()
        .into_iter()
        .map(|ProcessEntry { pid, name }| (pid, name))
        .collect();
    let engine_pipe = pipe(&session.docker_pipe, &processes);
    let ping = match daemon.engine_state() {
        Some(EngineState::Running) => match docker_api::ping(&session.docker_pipe).await {
            Ok(ping) => PingFacts::Answered(ping),
            Err(e) => PingFacts::Failed(e.to_string()),
        },
        Some(_) => {
            PingFacts::Skipped("the engine is not running, and a request would start it".to_owned())
        }
        None => PingFacts::Skipped("wispd is not running".to_owned()),
    };
    let config_path = session.paths.config_file();
    let config = Config::load(&config_path);
    let (bind_mounts, published_ports) = if matches!(ping, PingFacts::Answered(_)) {
        let limit = config
            .as_ref()
            .ok()
            .map(|loaded| loaded.config.docker.bind_mount_warn_mib);
        match crate::containers::probe(&session.docker_pipe, limit).await {
            Some((mounts, ports)) => (mounts, Some(ports)),
            None => (None, None),
        }
    } else {
        (None, None)
    };
    let docker_cli = docker_cli(session);
    Facts {
        wsl: wsl_info.as_ref().map_err(Problem::from).cloned(),
        wsl_settings: wsl::settings::inspect().map_err(|e| e.to_string()),
        inject_host_names: config
            .as_ref()
            .ok()
            .map(|loaded| loaded.config.docker.inject_host_docker_internal),
        gateway_override: config
            .as_ref()
            .is_ok_and(|loaded| loaded.config.docker.daemon.has_host_gateway()),
        default_distro: wsl::default_distribution().map_err(|e| e.to_string()),
        distro: DistroFacts {
            name: session.distro.as_str().to_owned(),
            registration,
        },
        bind_mounts,
        published_ports,
        firewall: firewall.ok().and_then(Result::ok),
        disk,
        config: config
            .map(|loaded| loaded.unknown_keys)
            .map_err(|e| Problem::new(e.code(), e.to_string())),
        config_path,
        daemon,
        engine_pipe,
        ping,
        context: crate::context::report().map_err(|e| Problem::new(e.code(), e.to_string())),
        docker_config: docker_config(),
        default_pipe: pipe(DEFAULT_ENGINE_PIPE, &processes),
        docker_desktop: docker_desktop(&processes),
        docker_cli,
    }
}

async fn registration(distro: &DistroName, install_dir: &Path) -> Result<Registration, Problem> {
    if !cli::is_registered(distro)
        .await
        .map_err(|e| Problem::from(&e))?
    {
        return Ok(Registration::NotRegistered);
    }
    match wsl::ensure_managed(distro, install_dir) {
        Ok(()) => Ok(Registration::Managed {
            base_path: wsl::base_path(distro)
                .ok()
                .flatten()
                .unwrap_or_else(|| install_dir.to_path_buf()),
        }),
        Err(e @ WslError::NotManaged { .. }) => Ok(Registration::Foreign {
            problem: Problem::from(&e),
        }),
        Err(e) => Err(Problem::from(&e)),
    }
}

async fn daemon(session: &Target) -> DaemonFacts {
    let client = match session.connect().await {
        Ok(Some(client)) => client,
        Ok(None) => return DaemonFacts::NotRunning,
        Err(e) => return DaemonFacts::Unreachable(Problem::from(&e)),
    };
    let server = client.server();
    DaemonFacts::Running {
        version: server.server.version.clone(),
        protocol_version: server.protocol_version.to_string(),
        state: client.get_state().await.map_err(|e| Problem::from(&e)),
        lazy_start: client
            .get_config()
            .await
            .ok()
            .map(|config| config.engine.lazy_start),
    }
}

fn pipe(name: &str, processes: &HashMap<u32, String>) -> PipeFacts {
    let state = probe::pipe_state(name).map_err(|e| e.to_string());
    let server = match &state {
        Ok(PipeState::Served { pid }) => processes.get(pid).cloned(),
        _ => None,
    };
    PipeFacts {
        name: name.to_owned(),
        state,
        server,
    }
}

fn docker_config() -> Result<DockerConfigFacts, Problem> {
    let dir = context::docker_config_dir().map_err(|e| Problem::new(e.code(), e.to_string()))?;
    docker_config_at(&dir)
}

pub(crate) fn docker_config_at(dir: &Path) -> Result<DockerConfigFacts, Problem> {
    let file = ConfigFile::load(dir).map_err(|e| Problem::new(e.code(), e.to_string()))?;
    Ok(DockerConfigFacts {
        path: file.path().to_path_buf(),
        uses_desktop_helper: context::uses_desktop_helper(&file.config),
        creds_store: file.config.creds_store,
    })
}

pub fn find_on_path(path_var: Option<&std::ffi::OsStr>, file: &str) -> Vec<PathBuf> {
    let Some(path_var) = path_var else {
        return Vec::new();
    };
    std::env::split_paths(path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(file))
        .filter(|candidate| candidate.is_file())
        .collect()
}

fn docker_cli(session: &Target) -> DockerCliFacts {
    let path = std::env::var_os("PATH");
    DockerCliFacts {
        on_path: find_on_path(path.as_deref(), &format!("docker{EXE_SUFFIX}")),
        desktop_helper_on_path: !find_on_path(
            path.as_deref(),
            &format!("docker-credential-desktop{EXE_SUFFIX}"),
        )
        .is_empty(),
        wisp_dirs: vec![session.paths.bin_dir(), session.paths.resources_dir.clone()],
    }
}

fn docker_desktop(processes: &HashMap<u32, String>) -> DockerDesktopFacts {
    let mut running: Vec<String> = processes
        .values()
        .filter(|name| is_docker_desktop_process(name))
        .cloned()
        .collect();
    running.sort();
    running.dedup();
    let installed = ["ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .flat_map(|base| {
            let base = PathBuf::from(base);
            [
                base.join("Docker").join("Docker"),
                base.join("Programs").join("Docker").join("Docker"),
            ]
        })
        .find(|dir| dir.join("Docker Desktop.exe").is_file());
    DockerDesktopFacts { installed, running }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_match_in_path_order() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        for dir in [&first, &second] {
            std::fs::write(dir.path().join("docker.exe"), b"").unwrap();
        }
        let path = std::env::join_paths([empty.path(), second.path(), first.path()]).unwrap();
        assert_eq!(
            find_on_path(Some(&path), "docker.exe"),
            [
                second.path().join("docker.exe"),
                first.path().join("docker.exe")
            ],
        );
        assert!(find_on_path(None, "docker.exe").is_empty());
    }
}
