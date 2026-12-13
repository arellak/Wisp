use std::path::PathBuf;

use super::{
    actions::{ActionUpdate, AfterPrune, Target, error_message, failure},
    api::ApiError,
    objects::{DockerObjects, NetworkSpec, VolumePrune, VolumeSpec},
};
use crate::state::resources::format::size;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeRequest {
    Create(VolumeSpec),
    Remove(Vec<String>),
    Prune(VolumePrune),
    Sizes,
    Inspect(String),
    Clone {
        source: String,
        target: String,
    },
    Empty {
        name: String,
        created: String,
    },
    Export {
        name: String,
        path: PathBuf,
        replace: bool,
    },
    Import {
        name: String,
        path: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkRequest {
    Create(NetworkSpec),
    Remove(Vec<Target>),
    Prune,
    Inspect(String),
}

fn failed(title: String, error: &ApiError) -> ActionUpdate {
    ActionUpdate::Failed {
        title,
        message: error_message(error),
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

pub async fn volume(
    api: &impl DockerObjects,
    request: VolumeRequest,
    after_prune: &AfterPrune,
) -> Option<ActionUpdate> {
    match request {
        VolumeRequest::Create(spec) => api
            .create_volume(&spec)
            .await
            .err()
            .map(|error| failed(format!("Could not create volume {}", spec.name), &error)),
        VolumeRequest::Remove(names) => {
            let mut errors = Vec::new();
            for name in &names {
                if let Err(error) = api.remove_volume(name).await {
                    errors.push((name.as_str(), error));
                }
            }
            failure("remove", "volume", &errors)
        }
        VolumeRequest::Prune(scope) => Some(match api.prune_volumes(scope).await {
            Ok(report) => {
                if report.deleted > 0 || report.reclaimed > 0 {
                    after_prune();
                }
                ActionUpdate::Succeeded {
                    title: format!("Reclaimed {}", size(report.reclaimed)),
                    message: format!("Removed {}.", plural(report.deleted, "volume")),
                }
            }
            Err(error) => failed("Could not prune volumes".to_owned(), &error),
        }),
        VolumeRequest::Sizes => Some(ActionUpdate::VolumeSizes(
            api.volume_sizes()
                .await
                .map_err(|error| error_message(&error)),
        )),
        VolumeRequest::Inspect(name) => {
            let detail = api
                .inspect_volume(&name)
                .await
                .map_err(|error| error_message(&error));
            Some(ActionUpdate::VolumeDetail(name, detail))
        }
        VolumeRequest::Clone { source, target } => {
            Some(match api.clone_volume(&source, &target).await {
                Ok(bytes) => ActionUpdate::Succeeded {
                    title: format!("Cloned {source}"),
                    message: format!("{} copied to {target}", size(clamp(bytes))),
                },
                Err(error) => failed(format!("Could not clone {source} into {target}"), &error),
            })
        }
        VolumeRequest::Empty { name, created } => {
            Some(match api.empty_volume(&name, &created).await {
                Ok(()) => ActionUpdate::Succeeded {
                    title: format!("Emptied {name}"),
                    message: "The volume is empty and keeps its name and labels.".to_owned(),
                },
                Err(error) => failed(format!("Could not empty {name}"), &error),
            })
        }
        VolumeRequest::Export {
            name,
            path,
            replace,
        } => Some(match api.export_volume(&name, &path, replace).await {
            Ok(bytes) => ActionUpdate::Succeeded {
                title: format!("Exported {name}"),
                message: format!("{} to {}", size(clamp(bytes)), path.display()),
            },
            Err(error) => failed(format!("Could not export {name}"), &error),
        }),
        VolumeRequest::Import { name, path } => Some(match api.import_volume(&name, &path).await {
            Ok(bytes) => ActionUpdate::Succeeded {
                title: format!("Imported into {name}"),
                message: format!("{} from {}", size(clamp(bytes)), path.display()),
            },
            Err(error) => failed(format!("Could not import into {name}"), &error),
        }),
    }
}

fn clamp(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

pub async fn network(api: &impl DockerObjects, request: NetworkRequest) -> Option<ActionUpdate> {
    match request {
        NetworkRequest::Create(spec) => api
            .create_network(&spec)
            .await
            .err()
            .map(|error| failed(format!("Could not create network {}", spec.name), &error)),
        NetworkRequest::Remove(targets) => {
            let mut errors = Vec::new();
            for target in &targets {
                if let Err(error) = api.remove_network(&target.id).await {
                    errors.push((target.name.as_str(), error));
                }
            }
            failure("remove", "network", &errors)
        }
        NetworkRequest::Prune => Some(match api.prune_networks().await {
            Ok(deleted) => ActionUpdate::Succeeded {
                title: "Pruned networks".to_owned(),
                message: format!("Removed {}.", plural(deleted, "unused network")),
            },
            Err(error) => failed("Could not prune networks".to_owned(), &error),
        }),
        NetworkRequest::Inspect(id) => {
            let detail = api
                .inspect_network(&id)
                .await
                .map_err(|error| error_message(&error));
            Some(ActionUpdate::NetworkDetail(id, detail))
        }
    }
}
