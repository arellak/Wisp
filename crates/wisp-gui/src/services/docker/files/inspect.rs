//! Inspection is read-only. Mutations use the container's own user and utilities.
mod text;

use std::{io, time::Duration};

use bollard::{
    Docker,
    models::{ChangeType, ContainerInspectResponse},
    query_parameters::{InspectContainerOptions, InspectImageOptions},
};
use tokio::time::timeout;

use crate::services::terminal::TerminalLauncher;

pub enum Task {
    Read,
    Apply {
        revision: String,
        replacement: Option<String>,
    },
    Changes,
    Toolbox(TerminalLauncher, bool),
}

pub enum View {
    Editor { revision: String, content: String },
    Applied { deleted: bool },
    Changes { rows: Vec<String>, total: usize },
    Toolbox,
}

const NOT_RUNNING: &str = "Start or resume this container before using this action.";
const MOUNT: &str =
    "Editing is limited to the container's writable layer. Mounts are read-only here.";
const BUSYBOX: &str = "Pull a trusted busybox:1.37 image before starting the toolbox.";

fn running(info: &ContainerInspectResponse, id: &str) -> io::Result<()> {
    if info.id.as_deref() != Some(id)
        || !info.state.as_ref().is_some_and(|s| {
            s.running == Some(true) && s.paused != Some(true) && s.restarting != Some(true)
        })
    {
        return Err(io::Error::other(NOT_RUNNING));
    }
    Ok(())
}

fn writable(info: &ContainerInspectResponse, path: &str) -> io::Result<()> {
    if info.host_config.as_ref().and_then(|h| h.readonly_rootfs) != Some(false) {
        return Err(io::Error::other(
            "This container has a read-only or unknown root filesystem.",
        ));
    }
    for mount in info.mounts.iter().flatten() {
        let root = mount
            .destination
            .as_deref()
            .unwrap_or("")
            .trim_end_matches('/');
        if path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        {
            return Err(io::Error::other(MOUNT));
        }
    }
    Ok(())
}

async fn toolbox(
    docker: &Docker,
    info: &ContainerInspectResponse,
    id: &str,
    launcher: TerminalLauncher,
    processes: bool,
) -> io::Result<View> {
    let mode = info
        .host_config
        .as_ref()
        .and_then(|h| h.network_mode.as_deref())
        .unwrap_or("");
    if matches!(mode, "" | "host") || mode.starts_with("container:") {
        return Err(io::Error::other(
            "Choose a container with its own network namespace.",
        ));
    }
    let image = docker
        .inspect_image("busybox:1.37", None::<InspectImageOptions>)
        .await
        .map_err(|_| io::Error::other(BUSYBOX))?;
    if image
        .config
        .and_then(|c| c.volumes)
        .is_some_and(|v| !v.is_empty())
    {
        return Err(io::Error::other(
            "The toolbox image must not declare volumes.",
        ));
    }
    let image = image.id.ok_or_else(|| io::Error::other(BUSYBOX))?;
    launcher.toolbox(id, &image, processes)?;
    Ok(View::Toolbox)
}

async fn inspect(docker: &Docker, id: &str, path: &str, task: Task) -> io::Result<View> {
    match task {
        Task::Changes => {
            let changes = docker
                .container_changes(id)
                .await
                .map_err(|_| io::Error::other("Cannot inspect the container's writable layer."))?
                .unwrap_or_default();
            let total = changes.len();
            let rows = changes
                .into_iter()
                .take(1000)
                .map(|change| {
                    let kind = match change.kind {
                        ChangeType::_0 => "Modified",
                        ChangeType::_1 => "Added",
                        ChangeType::_2 => "Deleted",
                    };
                    format!("{kind}  {}", change.path.escape_debug())
                })
                .collect();
            Ok(View::Changes { rows, total })
        }
        Task::Read => {
            let (revision, content) = text::read(docker, id, path).await?;
            Ok(View::Editor { revision, content })
        }
        task => {
            let info = docker
                .inspect_container(id, None::<InspectContainerOptions>)
                .await
                .map_err(|_| {
                    io::Error::other("Cannot verify the selected container. Refresh and retry.")
                })?;
            running(&info, id)?;
            if let Task::Toolbox(launcher, processes) = task {
                return toolbox(docker, &info, id, launcher, processes).await;
            }
            let Task::Apply {
                revision,
                replacement,
            } = task
            else {
                unreachable!()
            };
            writable(&info, path)?;
            text::apply(docker, id, path, &revision, replacement.as_deref()).await?;
            Ok(View::Applied {
                deleted: replacement.is_none(),
            })
        }
    }
}

pub(super) async fn run(docker: &Docker, id: &str, path: &str, task: Task) -> io::Result<View> {
    timeout(Duration::from_secs(30), inspect(docker, id, path, task))
        .await
        .map_err(|_| {
            io::Error::other("Action timed out. Refresh to check the container before retrying.")
        })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::{ContainerState, HostConfig, MountPoint};

    #[test]
    fn stopped_replaced_paused_and_read_only_targets_are_rejected() {
        let mut info = ContainerInspectResponse {
            id: Some("selected".into()),
            host_config: Some(HostConfig {
                readonly_rootfs: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(running(&info, "selected").is_err());
        info.state = Some(ContainerState {
            running: Some(true),
            paused: Some(true),
            ..Default::default()
        });
        assert!(running(&info, "selected").is_err());
        info.state.as_mut().unwrap().paused = Some(false);
        assert!(running(&info, "other").is_err());
        running(&info, "selected").unwrap();
        assert!(writable(&info, "/config").is_err());
        info.host_config.as_mut().unwrap().readonly_rootfs = Some(false);
        info.mounts = Some(vec![MountPoint {
            destination: Some("/data".into()),
            ..Default::default()
        }]);
        assert!(writable(&info, "/data/a").is_err());
        assert!(writable(&info, "/data").is_err());
        writable(&info, "/data-other").unwrap();
    }
}
