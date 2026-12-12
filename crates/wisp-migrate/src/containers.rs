//! Opt-in recreation of standalone containers (`docs/research/docker-desktop-layout.md`,
//! section 8): a stopped copy is created on the target from the source's inspect data,
//! diffed against its image so the image's defaults are not frozen into it. The copy is never
//! started, and its writable layer is not copied.

use std::{collections::HashMap, fmt};

use bollard::{
    models::{
        ContainerConfig, ContainerCreateBody, ContainerInspectResponse, EndpointSettings,
        HostConfig, HostConfigLogConfig, ImageConfig, ImageInspect, Mount, MountType,
        NetworkingConfig, RestartPolicyNameEnum,
    },
    query_parameters::{CreateContainerOptions, RemoveContainerOptions},
};
use serde::Serialize;

use crate::{engine::Engine, error::MigrateError, inventory::is_anonymous_name, plan::VolumeSkip};

const DOCKER_SOCKETS: [&str; 2] = ["/var/run/docker.sock", "/run/docker.sock"];
/// Where Docker Desktop mounts the Windows drives in its VM.
const DRIVE_MOUNTS: [&str; 3] = ["/run/desktop/mnt/host/", "/host_mnt/", "/mnt/host/"];
/// `ExtraHosts` entries Docker Desktop adds itself; Wisp provides its own (GH-28).
const DESKTOP_HOSTS: [&str; 2] = ["host.docker.internal:", "gateway.docker.internal:"];
const BUILTIN_NETWORKS: [&str; 4] = ["bridge", "default", "host", "none"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Namespace {
    Network,
    Pid,
    Ipc,
}

impl fmt::Display for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Network => "network",
            Self::Pid => "PID",
            Self::Ipc => "IPC",
        })
    }
}

/// Why a standalone container is not recreated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContainerSkip {
    NotSelected,
    Recreated {
        name: String,
    },
    Unreadable {
        error: String,
    },
    AutoRemove,
    SharedNamespace {
        namespace: Namespace,
        container: String,
    },
    HostNamespace {
        namespace: Namespace,
    },
    Devices {
        devices: Vec<String>,
    },
    BindOutsideDrives {
        source: String,
    },
    NameTaken {
        name: String,
    },
    ImageMissing {
        image: String,
    },
    /// The target's image of that reference is not the one the container was created from.
    ImageConflict {
        image: String,
        id: String,
    },
    NetworkMissing {
        network: String,
    },
    /// A volume the container keeps data in is neither copied by this run nor on Wisp, so
    /// the copy would start with an empty one.
    VolumeNotCopied {
        volume: String,
        reason: VolumeSkip,
    },
    /// The copy an earlier run created lacks these volumes of the original (GH-170).
    RecreatedWithoutData {
        name: String,
        volumes: Vec<String>,
        running: bool,
    },
    /// The volume's copy failed in this run, or it left Wisp after the plan.
    VolumeNotReady {
        volume: String,
    },
}

impl fmt::Display for ContainerSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSelected => f.write_str("not selected"),
            Self::Recreated { name } => write!(f, "an earlier run recreated it as {name}"),
            Self::Unreadable { error } => write!(f, "its configuration cannot be read: {error}"),
            Self::AutoRemove => f.write_str("it removes itself when it stops (--rm)"),
            Self::SharedNamespace {
                namespace,
                container,
            } => write!(
                f,
                "it shares the {namespace} namespace of container {container}",
            ),
            Self::HostNamespace { namespace } => write!(
                f,
                "it uses the host's {namespace} namespace, which is Docker Desktop's VM",
            ),
            Self::Devices { devices } => write!(
                f,
                "it uses host devices ({}) that Wisp's VM does not have",
                devices.join(", "),
            ),
            Self::BindOutsideDrives { source } => write!(
                f,
                "it bind-mounts {source}, which is not on a Windows drive",
            ),
            Self::NameTaken { name } => {
                write!(f, "Wisp already has containers named {name} and {name}-dd",)
            }
            Self::ImageMissing { image } => write!(
                f,
                "its image {image} is not on Wisp; migrate the image as well",
            ),
            Self::ImageConflict { image, id } => write!(
                f,
                "Wisp's {image} is another image than the one it was created from ({id}); \
                 copy image {id} to Wisp, with --overwrite if the tag is taken, and run again",
            ),
            Self::NetworkMissing { network } => write!(
                f,
                "its network {network} is not on Wisp; create it with `docker network create \
                 {network}` and retry",
            ),
            Self::VolumeNotCopied {
                volume,
                reason: VolumeSkip::NotSelected,
            } => write!(
                f,
                "it keeps data in volume {volume}, which this run leaves out; drop \
                 --no-volumes, or add --volume {volume}",
            ),
            Self::VolumeNotCopied { volume, reason } => write!(
                f,
                "it keeps data in volume {volume}, which is not copied: {reason}",
            ),
            Self::RecreatedWithoutData {
                name,
                volumes,
                running: true,
            } => write!(
                f,
                "an earlier run recreated it as {name} without its data in volume {}; stop \
                 {name} on Wisp and run again with --overwrite to replace that copy",
                volumes.join(", "),
            ),
            Self::RecreatedWithoutData { name, volumes, .. } => write!(
                f,
                "an earlier run recreated it as {name} without its data in volume {}; pass \
                 --overwrite to replace that copy, or remove it on Wisp (`docker rm {name}` \
                 keeps its volumes) and run again",
                volumes.join(", "),
            ),
            Self::VolumeNotReady { volume } => write!(
                f,
                "its volume {volume} did not reach Wisp in this run; run `wisp migrate` again",
            ),
        }
    }
}

/// What the copy leaves out on purpose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContainerWarning {
    /// Left out, so the copy does not start with Wisp's engine.
    RestartPolicy {
        policy: String,
    },
    /// Only the first network is joined on creation.
    OtherNetworks {
        networks: Vec<String>,
    },
    Gpu,
}

impl fmt::Display for ContainerWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RestartPolicy { policy } => write!(
                f,
                "restart policy {policy} is left out so it does not start by itself; set it \
                 with `docker update --restart {policy}` once it runs",
            ),
            Self::OtherNetworks { networks } => write!(
                f,
                "connect it to {} with `docker network connect`",
                networks.join(", "),
            ),
            Self::Gpu => f.write_str("it asks for GPUs, which Wisp may not provide"),
        }
    }
}

/// Whether a standalone container can be recreated, from its inspect data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "recreation", rename_all = "snake_case")]
pub enum Recreation {
    Possible { warnings: Vec<ContainerWarning> },
    Impossible { reason: ContainerSkip },
}

/// The create request for the copy.
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub body: ContainerCreateBody,
    /// The image reference as the source names it.
    pub image: String,
    /// A network the target must already have.
    pub network: Option<String>,
    pub warnings: Vec<ContainerWarning>,
}

impl Spec {
    pub fn recreation(spec: &Result<Self, ContainerSkip>) -> Recreation {
        match spec {
            Ok(spec) => Recreation::Possible {
                warnings: spec.warnings.clone(),
            },
            Err(reason) => Recreation::Impossible {
                reason: reason.clone(),
            },
        }
    }
}

/// Builds the copy's create request from the container's and its image's inspect data.
pub fn spec(
    inspect: &ContainerInspectResponse,
    image: Option<&ImageConfig>,
) -> Result<Spec, ContainerSkip> {
    let config = inspect.config.clone().unwrap_or_default();
    let host = inspect.host_config.clone().unwrap_or_default();
    if host.auto_remove == Some(true) {
        return Err(ContainerSkip::AutoRemove);
    }
    for (namespace, mode) in [
        (Namespace::Network, &host.network_mode),
        (Namespace::Pid, &host.pid_mode),
        (Namespace::Ipc, &host.ipc_mode),
    ] {
        let mode = mode.as_deref().unwrap_or_default();
        if let Some(container) = mode.strip_prefix("container:") {
            return Err(ContainerSkip::SharedNamespace {
                namespace,
                container: container.to_owned(),
            });
        }
        if mode == "host" {
            return Err(ContainerSkip::HostNamespace { namespace });
        }
    }
    let devices: Vec<String> = host
        .devices
        .iter()
        .flatten()
        .filter_map(|device| device.path_on_host.clone())
        .collect();
    if !devices.is_empty() {
        return Err(ContainerSkip::Devices { devices });
    }
    let mut warnings = Vec::new();
    let restart = host
        .restart_policy
        .as_ref()
        .and_then(|policy| policy.name)
        .filter(|name| {
            !matches!(
                name,
                RestartPolicyNameEnum::NO | RestartPolicyNameEnum::EMPTY,
            )
        });
    if let Some(name) = restart {
        warnings.push(ContainerWarning::RestartPolicy {
            policy: name.to_string(),
        });
    }
    if host.device_requests.as_ref().is_some_and(|r| !r.is_empty()) {
        warnings.push(ContainerWarning::Gpu);
    }
    let (networking, network, others) = networking(inspect, &host);
    if !others.is_empty() {
        warnings.push(ContainerWarning::OtherNetworks { networks: others });
    }
    let image_ref = config
        .image
        .clone()
        .or_else(|| inspect.image.clone())
        .unwrap_or_default();
    let mut body = container_config(&config, image, inspect.id.as_deref());
    body.image = Some(image_ref.clone());
    let mut host = host_config(host)?;
    name_anonymous_volumes(inspect, &mut host, &mut body.volumes);
    body.host_config = Some(host);
    body.networking_config = networking;
    Ok(Spec {
        body,
        image: image_ref,
        network,
        warnings,
    })
}

fn differs<T: PartialEq>(value: Option<T>, image: Option<T>) -> Option<T> {
    (value != image).then_some(value).flatten()
}

fn container_config(
    config: &ContainerConfig,
    image: Option<&ImageConfig>,
    id: Option<&str>,
) -> ContainerCreateBody {
    let image = image.cloned().unwrap_or_default();
    let entrypoint = differs(config.entrypoint.clone(), image.entrypoint.clone());
    let cmd = if entrypoint.is_some() {
        config.cmd.clone()
    } else {
        differs(config.cmd.clone(), image.cmd.clone())
    };
    let added = |values: &Option<Vec<String>>, defaults: &Option<Vec<String>>| {
        let values: Vec<String> = values
            .iter()
            .flatten()
            .filter(|value| !defaults.iter().flatten().any(|d| d == *value))
            .cloned()
            .collect();
        (!values.is_empty()).then_some(values)
    };
    let labels: HashMap<String, String> = config
        .labels
        .iter()
        .flatten()
        .filter(|(key, value)| {
            image.labels.as_ref().and_then(|labels| labels.get(*key)) != Some(*value)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let hostname = config.hostname.clone().filter(|name| {
        !name.is_empty() && id.is_none_or(|id| !(name.len() == 12 && id.starts_with(name.as_str())))
    });
    ContainerCreateBody {
        hostname,
        domainname: config.domainname.clone().filter(|name| !name.is_empty()),
        user: differs(config.user.clone(), image.user.clone()),
        attach_stdin: config.attach_stdin,
        attach_stdout: config.attach_stdout,
        attach_stderr: config.attach_stderr,
        exposed_ports: added(&config.exposed_ports, &image.exposed_ports),
        tty: config.tty,
        open_stdin: config.open_stdin,
        stdin_once: config.stdin_once,
        env: added(&config.env, &image.env),
        cmd,
        healthcheck: differs(config.healthcheck.clone(), image.healthcheck.clone()),
        volumes: added(&config.volumes, &image.volumes),
        working_dir: differs(config.working_dir.clone(), image.working_dir.clone()),
        entrypoint,
        labels: (!labels.is_empty()).then_some(labels),
        stop_signal: differs(config.stop_signal.clone(), image.stop_signal.clone()),
        stop_timeout: config.stop_timeout,
        shell: differs(config.shell.clone(), image.shell.clone()),
        ..ContainerCreateBody::default()
    }
}

fn host_config(host: HostConfig) -> Result<HostConfig, ContainerSkip> {
    let binds = host
        .binds
        .iter()
        .flatten()
        .map(|bind| translate_bind(bind))
        .collect::<Result<Vec<_>, _>>()?;
    let mut mounts = host.mounts.clone().unwrap_or_default();
    for mount in &mut mounts {
        match mount.typ {
            Some(MountType::BIND) => {
                let source = mount.source.clone().unwrap_or_default();
                mount.source = Some(
                    translate_source(&source).ok_or(ContainerSkip::BindOutsideDrives { source })?,
                );
            }
            Some(MountType::NPIPE) => {
                return Err(ContainerSkip::BindOutsideDrives {
                    source: mount.source.clone().unwrap_or_default(),
                });
            }
            _ => {}
        }
    }
    let extra_hosts: Vec<String> = host
        .extra_hosts
        .iter()
        .flatten()
        .filter(|entry| !DESKTOP_HOSTS.iter().any(|h| entry.starts_with(h)))
        .cloned()
        .collect();
    let log_config = host.log_config.clone().filter(|log| !is_default_log(log));
    Ok(HostConfig {
        binds: (!binds.is_empty()).then_some(binds),
        mounts: (!mounts.is_empty()).then_some(mounts),
        port_bindings: host.port_bindings,
        publish_all_ports: host.publish_all_ports,
        network_mode: host.network_mode,
        cap_add: host.cap_add,
        cap_drop: host.cap_drop,
        privileged: host.privileged,
        device_requests: host.device_requests,
        extra_hosts: (!extra_hosts.is_empty()).then_some(extra_hosts),
        dns: host.dns,
        dns_options: host.dns_options,
        dns_search: host.dns_search,
        tmpfs: host.tmpfs,
        shm_size: host.shm_size,
        sysctls: host.sysctls,
        ulimits: host.ulimits,
        memory: host.memory,
        memory_swap: host.memory_swap,
        nano_cpus: host.nano_cpus,
        cpu_shares: host.cpu_shares,
        cpuset_cpus: host.cpuset_cpus,
        pids_limit: host.pids_limit,
        security_opt: host.security_opt,
        init: host.init,
        readonly_rootfs: host.readonly_rootfs,
        group_add: host.group_add,
        volumes_from: host.volumes_from,
        links: host.links,
        oom_score_adj: host.oom_score_adj,
        userns_mode: host.userns_mode,
        log_config,
        ..HostConfig::default()
    })
}

/// An anonymous volume comes from an image `VOLUME`, `-v /path` or `--mount` without a
/// source, so the target would create a new, empty one. The copy mounts the migrated volume
/// by name at the same path instead (GH-170).
fn name_anonymous_volumes(
    inspect: &ContainerInspectResponse,
    host: &mut HostConfig,
    volumes: &mut Option<Vec<String>>,
) {
    let anonymous = inspect.mounts.iter().flatten().filter_map(|point| {
        let name = point.name.as_deref()?;
        let destination = point.destination.as_deref()?;
        (point.typ.as_deref() == Some("volume") && is_anonymous_name(name)).then_some((
            name,
            destination,
            point.rw.unwrap_or(true),
        ))
    });
    for (name, destination, rw) in anonymous {
        let named_bind = host.binds.iter().flatten().any(|bind| {
            bind.split_once(':')
                .is_some_and(|(source, _)| source == name)
        });
        let mounts = host.mounts.get_or_insert_with(Vec::new);
        if named_bind || mounts.iter().any(|m| m.source.as_deref() == Some(name)) {
            continue;
        }
        let sourceless = mounts.iter_mut().find(|m| {
            m.typ == Some(MountType::VOLUME)
                && m.target.as_deref() == Some(destination)
                && m.source.as_deref().is_none_or(str::is_empty)
        });
        match sourceless {
            Some(mount) => mount.source = Some(name.to_owned()),
            None => mounts.push(Mount {
                typ: Some(MountType::VOLUME),
                source: Some(name.to_owned()),
                target: Some(destination.to_owned()),
                read_only: (!rw).then_some(true),
                ..Mount::default()
            }),
        }
        if let Some(paths) = volumes.as_mut() {
            paths.retain(|path| path != destination);
        }
    }
    if host.mounts.as_ref().is_some_and(Vec::is_empty) {
        host.mounts = None;
    }
    if volumes.as_ref().is_some_and(Vec::is_empty) {
        *volumes = None;
    }
}

fn is_default_log(log: &HostConfigLogConfig) -> bool {
    log.typ.as_deref().is_none_or(|typ| typ == "json-file")
        && log.config.as_ref().is_none_or(HashMap::is_empty)
}

/// The network the copy joins on creation with its endpoint settings, the user-defined
/// network the target must have, and the networks left for later.
fn networking(
    inspect: &ContainerInspectResponse,
    host: &HostConfig,
) -> (Option<NetworkingConfig>, Option<String>, Vec<String>) {
    let networks = inspect
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.clone())
        .unwrap_or_default();
    let mode = host.network_mode.clone().unwrap_or_default();
    let primary = if mode.is_empty() || mode == "default" {
        "bridge".to_owned()
    } else {
        mode
    };
    let name = inspect
        .name
        .as_deref()
        .unwrap_or_default()
        .trim_start_matches('/');
    let short_id: String = inspect
        .id
        .iter()
        .flat_map(|id| id.chars())
        .take(12)
        .collect();
    let endpoint = networks.get(&primary).map(|endpoint| EndpointSettings {
        ipam_config: endpoint.ipam_config.clone(),
        links: endpoint.links.clone(),
        mac_address: endpoint.mac_address.clone().filter(|mac| !mac.is_empty()),
        aliases: endpoint
            .aliases
            .clone()
            .map(|aliases| {
                aliases
                    .into_iter()
                    .filter(|alias| *alias != name && *alias != short_id)
                    .collect::<Vec<_>>()
            })
            .filter(|aliases| !aliases.is_empty()),
        driver_opts: endpoint.driver_opts.clone(),
        ..EndpointSettings::default()
    });
    let mut others: Vec<String> = networks.into_keys().filter(|n| *n != primary).collect();
    others.sort();
    let user_network = (!BUILTIN_NETWORKS.contains(&primary.as_str())).then(|| primary.clone());
    let networking = endpoint
        .filter(|endpoint| *endpoint != EndpointSettings::default())
        .map(|endpoint| NetworkingConfig {
            endpoints_config: Some(HashMap::from([(primary, endpoint)])),
        });
    (networking, user_network, others)
}

/// `source:target[:options]`; a Windows source has a colon after its drive letter.
fn translate_bind(bind: &str) -> Result<String, ContainerSkip> {
    let split = if is_windows_path(bind) {
        bind[2..].find(':').map(|i| i + 2)
    } else {
        bind.find(':')
    };
    let Some(split) = split else {
        return Ok(bind.to_owned());
    };
    let (source, rest) = bind.split_at(split);
    if !source.contains(['/', '\\']) {
        return Ok(bind.to_owned());
    }
    let translated = translate_source(source).ok_or_else(|| ContainerSkip::BindOutsideDrives {
        source: source.to_owned(),
    })?;
    Ok(format!("{translated}{rest}"))
}

fn is_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// A bind source in the Windows form Wisp's relay translates, or `None` when it lies outside
/// the Windows drives.
fn translate_source(source: &str) -> Option<String> {
    if is_windows_path(source) || DOCKER_SOCKETS.contains(&source) {
        return Some(source.to_owned());
    }
    DRIVE_MOUNTS.iter().find_map(|prefix| {
        let rest = source.strip_prefix(prefix)?;
        let (drive, path) = rest.split_once('/').unwrap_or((rest, ""));
        let mut letters = drive.chars();
        let letter = letters.next().filter(char::is_ascii_alphabetic)?;
        if letters.next().is_some() {
            return None;
        }
        Some(format!(
            "{}:\\{}",
            letter.to_ascii_uppercase(),
            path.replace('/', "\\"),
        ))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerOutcome {
    Created { id: String, name: String },
    Skipped(ContainerSkip),
}

/// Creates one copy on the target; nothing is ever started.
pub struct ContainerJob<'a> {
    pub source: &'a Engine,
    pub target: &'a Engine,
}

impl ContainerJob<'_> {
    /// Removes the copy an earlier run created, which must be stopped; its volumes stay.
    pub async fn remove_copy(&self, id: &str) -> Result<(), MigrateError> {
        let options = RemoveContainerOptions {
            v: false,
            force: false,
            link: false,
        };
        match self.target.api.remove_container(id, Some(options)).await {
            Ok(())
            | Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            Err(source) => Err(self
                .target
                .api_error(format!("remove the earlier copy {id}"))(
                source
            )),
        }
    }

    /// `image_id` maps a source image ID to the target's, for containers whose image is
    /// known by ID only. Every volume in `volumes` must be on the target already.
    pub async fn recreate(
        &self,
        id: &str,
        name: &str,
        volumes: &[String],
        image_id: impl Fn(&str) -> Option<String>,
    ) -> Result<ContainerOutcome, MigrateError> {
        for volume in volumes {
            if self.target.inspect_volume(volume).await?.is_none() {
                return Ok(ContainerOutcome::Skipped(ContainerSkip::VolumeNotReady {
                    volume: volume.clone(),
                }));
            }
        }
        let inspect = self.source.inspect_container(id).await?;
        let image = match inspect.image.as_deref() {
            Some(image) => self.source.inspect_image(image).await?,
            None => None,
        };
        let mut spec = match spec(&inspect, image.as_ref().and_then(|i| i.config.as_ref())) {
            Ok(spec) => spec,
            Err(reason) => return Ok(ContainerOutcome::Skipped(reason)),
        };
        let reference = match self
            .target_image(&spec.image, image.as_ref(), image_id)
            .await?
        {
            Ok(reference) => reference,
            Err(reason) => return Ok(ContainerOutcome::Skipped(reason)),
        };
        if let Some(network) = spec.network.clone()
            && !self.target.has_network(&network).await?
        {
            return Ok(ContainerOutcome::Skipped(ContainerSkip::NetworkMissing {
                network,
            }));
        }
        spec.body.image = Some(reference);
        let options = CreateContainerOptions {
            name: Some(name.to_owned()),
            platform: String::new(),
        };
        let created = self
            .target
            .api
            .create_container(Some(options), spec.body)
            .await
            .map_err(self.target.api_error(format!("create container {name}")))?;
        Ok(ContainerOutcome::Created {
            id: created.id,
            name: name.to_owned(),
        })
    }

    /// The reference the copy is created from, which must name the very image the source
    /// container runs: a tag may point elsewhere on the target (GH-95), or the source may
    /// have moved it after the container was created.
    async fn target_image(
        &self,
        named: &str,
        source: Option<&ImageInspect>,
        image_id: impl Fn(&str) -> Option<String>,
    ) -> Result<Result<String, ContainerSkip>, MigrateError> {
        let Some(source_id) = source.and_then(|image| image.id.as_deref()) else {
            return Ok(Err(ContainerSkip::ImageMissing {
                image: named.to_owned(),
            }));
        };
        let loaded_as = image_id(source_id);
        let digests = source
            .and_then(|image| image.repo_digests.as_ref())
            .cloned()
            .unwrap_or_default();
        let same = |found: &ImageInspect| {
            let id = found.id.as_deref();
            id == Some(source_id)
                || (id.is_some() && id == loaded_as.as_deref())
                || found
                    .repo_digests
                    .iter()
                    .flatten()
                    .any(|digest| digests.contains(digest))
        };
        let mut taken = false;
        if !named.starts_with("sha256:")
            && let Some(found) = self.target.inspect_image(named).await?
        {
            if same(&found) {
                return Ok(Ok(named.to_owned()));
            }
            taken = true;
        }
        for id in loaded_as.iter().map(String::as_str).chain([source_id]) {
            if let Some(found) = self.target.inspect_image(id).await?
                && same(&found)
            {
                return Ok(Ok(found.id.unwrap_or_else(|| id.to_owned())));
            }
        }
        Ok(Err(if taken {
            ContainerSkip::ImageConflict {
                image: named.to_owned(),
                id: short_id(source_id),
            }
        } else {
            ContainerSkip::ImageMissing {
                image: named.to_owned(),
            }
        }))
    }
}

fn short_id(id: &str) -> String {
    id.trim_start_matches("sha256:").chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use bollard::models::{DeviceMapping, MountPoint, NetworkSettings, RestartPolicy};

    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn inspect(config: ContainerConfig, host: HostConfig) -> ContainerInspectResponse {
        ContainerInspectResponse {
            id: Some(ID.to_owned()),
            name: Some("/web".to_owned()),
            image: Some("sha256:abc".to_owned()),
            config: Some(config),
            host_config: Some(host),
            network_settings: Some(NetworkSettings {
                networks: Some(HashMap::from([(
                    "bridge".to_owned(),
                    EndpointSettings {
                        aliases: Some(vec!["web".to_owned(), ID[..12].to_owned()]),
                        ip_address: Some("172.17.0.2".to_owned()),
                        ..EndpointSettings::default()
                    },
                )])),
                ..NetworkSettings::default()
            }),
            ..ContainerInspectResponse::default()
        }
    }

    fn strings(values: &[&str]) -> Option<Vec<String>> {
        Some(values.iter().map(|v| (*v).to_owned()).collect())
    }

    fn nginx() -> ImageConfig {
        ImageConfig {
            env: strings(&["PATH=/usr/bin", "NGINX_VERSION=1.27"]),
            cmd: strings(&["nginx", "-g", "daemon off;"]),
            entrypoint: strings(&["/docker-entrypoint.sh"]),
            exposed_ports: strings(&["80/tcp"]),
            labels: Some(HashMap::from([(
                "maintainer".to_owned(),
                "NGINX".to_owned(),
            )])),
            stop_signal: Some("SIGQUIT".to_owned()),
            working_dir: Some(String::new()),
            ..ImageConfig::default()
        }
    }

    #[test]
    fn only_what_differs_from_the_image_is_carried_over() {
        let config = ContainerConfig {
            hostname: Some(ID[..12].to_owned()),
            image: Some("nginx:1.27".to_owned()),
            env: strings(&["PATH=/usr/bin", "NGINX_VERSION=1.27", "MODE=prod"]),
            cmd: strings(&["nginx", "-g", "daemon off;"]),
            entrypoint: strings(&["/docker-entrypoint.sh"]),
            exposed_ports: strings(&["80/tcp", "443/tcp"]),
            labels: Some(HashMap::from([
                ("maintainer".to_owned(), "NGINX".to_owned()),
                ("team".to_owned(), "web".to_owned()),
            ])),
            stop_signal: Some("SIGQUIT".to_owned()),
            working_dir: Some(String::new()),
            ..ContainerConfig::default()
        };
        let host = HostConfig {
            binds: strings(&[
                r"C:\src\site:/usr/share/nginx/html:ro",
                "/run/desktop/mnt/host/d/logs:/var/log/nginx",
                "certs:/etc/certs",
                "/var/run/docker.sock:/var/run/docker.sock",
            ]),
            network_mode: Some("bridge".to_owned()),
            restart_policy: Some(RestartPolicy {
                name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                maximum_retry_count: Some(0),
            }),
            extra_hosts: strings(&["host.docker.internal:host-gateway", "db:10.0.0.5"]),
            log_config: Some(HostConfigLogConfig {
                typ: Some("json-file".to_owned()),
                config: Some(HashMap::new()),
            }),
            ..HostConfig::default()
        };

        let spec = spec(&inspect(config, host), Some(&nginx())).unwrap();

        let body = &spec.body;
        assert_eq!(spec.image, "nginx:1.27");
        assert_eq!(body.image.as_deref(), Some("nginx:1.27"));
        assert_eq!(body.hostname, None);
        assert_eq!(body.env, strings(&["MODE=prod"]));
        assert_eq!(body.cmd, None);
        assert_eq!(body.entrypoint, None);
        assert_eq!(body.exposed_ports, strings(&["443/tcp"]));
        assert_eq!(
            body.labels,
            Some(HashMap::from([("team".to_owned(), "web".to_owned())])),
        );
        assert_eq!(body.stop_signal, None);
        let host = body.host_config.as_ref().unwrap();
        assert_eq!(
            host.binds,
            strings(&[
                r"C:\src\site:/usr/share/nginx/html:ro",
                r"D:\logs:/var/log/nginx",
                "certs:/etc/certs",
                "/var/run/docker.sock:/var/run/docker.sock",
            ]),
        );
        assert_eq!(host.restart_policy, None);
        assert_eq!(host.extra_hosts, strings(&["db:10.0.0.5"]));
        assert_eq!(host.log_config, None);
        assert_eq!(body.networking_config, None);
        assert_eq!(spec.network, None);
        assert_eq!(
            spec.warnings,
            [ContainerWarning::RestartPolicy {
                policy: "unless-stopped".to_owned(),
            }],
        );
    }

    #[test]
    fn a_changed_entrypoint_keeps_the_command() {
        let config = ContainerConfig {
            image: Some("nginx:1.27".to_owned()),
            entrypoint: strings(&["sh", "-c"]),
            cmd: strings(&["nginx", "-g", "daemon off;"]),
            ..ContainerConfig::default()
        };
        let spec = spec(&inspect(config, HostConfig::default()), Some(&nginx())).unwrap();
        assert_eq!(spec.body.entrypoint, strings(&["sh", "-c"]));
        assert_eq!(spec.body.cmd, strings(&["nginx", "-g", "daemon off;"]));
    }

    #[test]
    fn a_user_network_is_joined_with_its_aliases_and_the_rest_is_a_warning() {
        let mut inspect = inspect(
            ContainerConfig::default(),
            HostConfig {
                network_mode: Some("shop".to_owned()),
                ..HostConfig::default()
            },
        );
        inspect.network_settings = Some(NetworkSettings {
            networks: Some(HashMap::from([
                (
                    "shop".to_owned(),
                    EndpointSettings {
                        aliases: Some(vec!["web".to_owned(), "api".to_owned()]),
                        ..EndpointSettings::default()
                    },
                ),
                ("metrics".to_owned(), EndpointSettings::default()),
            ])),
            ..NetworkSettings::default()
        });
        let spec = spec(&inspect, None).unwrap();
        assert_eq!(spec.network.as_deref(), Some("shop"));
        let endpoints = spec
            .body
            .networking_config
            .and_then(|n| n.endpoints_config)
            .unwrap();
        assert_eq!(endpoints["shop"].aliases, strings(&["api"]));
        assert_eq!(
            spec.warnings,
            [ContainerWarning::OtherNetworks {
                networks: vec!["metrics".to_owned()],
            }],
        );
    }

    #[test]
    fn configurations_wisp_cannot_reproduce_are_skipped_with_a_reason() {
        let skip = |host: HostConfig| spec(&inspect(ContainerConfig::default(), host), None);
        assert_eq!(
            skip(HostConfig {
                auto_remove: Some(true),
                ..HostConfig::default()
            }),
            Err(ContainerSkip::AutoRemove),
        );
        assert_eq!(
            skip(HostConfig {
                network_mode: Some("host".to_owned()),
                ..HostConfig::default()
            }),
            Err(ContainerSkip::HostNamespace {
                namespace: Namespace::Network,
            }),
        );
        assert_eq!(
            skip(HostConfig {
                pid_mode: Some("container:db".to_owned()),
                ..HostConfig::default()
            }),
            Err(ContainerSkip::SharedNamespace {
                namespace: Namespace::Pid,
                container: "db".to_owned(),
            }),
        );
        assert_eq!(
            skip(HostConfig {
                devices: Some(vec![DeviceMapping {
                    path_on_host: Some("/dev/ttyUSB0".to_owned()),
                    path_in_container: Some("/dev/ttyUSB0".to_owned()),
                    cgroup_permissions: Some("rwm".to_owned()),
                }]),
                ..HostConfig::default()
            }),
            Err(ContainerSkip::Devices {
                devices: vec!["/dev/ttyUSB0".to_owned()],
            }),
        );
        assert_eq!(
            skip(HostConfig {
                binds: strings(&["/home/me/src:/src"]),
                ..HostConfig::default()
            }),
            Err(ContainerSkip::BindOutsideDrives {
                source: "/home/me/src".to_owned(),
            }),
        );
        assert_eq!(
            skip(HostConfig {
                mounts: Some(vec![Mount {
                    typ: Some(MountType::BIND),
                    source: Some(r"\\wsl$\Ubuntu\home\me".to_owned()),
                    target: Some("/src".to_owned()),
                    ..Mount::default()
                }]),
                ..HostConfig::default()
            }),
            Err(ContainerSkip::BindOutsideDrives {
                source: r"\\wsl$\Ubuntu\home\me".to_owned(),
            }),
        );
    }

    fn volume_point(name: &str, destination: &str, rw: bool) -> MountPoint {
        MountPoint {
            typ: Some("volume".to_owned()),
            name: Some(name.to_owned()),
            source: Some(format!("/var/lib/docker/volumes/{name}/_data")),
            destination: Some(destination.to_owned()),
            driver: Some("local".to_owned()),
            rw: Some(rw),
            ..MountPoint::default()
        }
    }

    #[test]
    fn anonymous_volumes_are_mounted_by_name_at_their_path() {
        let (image_volume, cli_volume, mount_volume, named_hex) = (
            "a".repeat(64),
            "b".repeat(64),
            "c".repeat(64),
            "d".repeat(64),
        );
        let config = ContainerConfig {
            image: Some("postgres:18".to_owned()),
            volumes: strings(&["/var/lib/postgresql", "/cache"]),
            ..ContainerConfig::default()
        };
        let host = HostConfig {
            binds: strings(&["pgconf:/etc/postgresql", &format!("{named_hex}:/explicit")]),
            mounts: Some(vec![
                Mount {
                    typ: Some(MountType::BIND),
                    source: Some(r"C:\src".to_owned()),
                    target: Some("/src".to_owned()),
                    ..Mount::default()
                },
                Mount {
                    typ: Some(MountType::VOLUME),
                    target: Some("/scratch".to_owned()),
                    read_only: Some(true),
                    ..Mount::default()
                },
            ]),
            ..HostConfig::default()
        };
        let mut inspect = inspect(config, host);
        inspect.mounts = Some(vec![
            volume_point(&image_volume, "/var/lib/postgresql", true),
            volume_point(&cli_volume, "/cache", false),
            volume_point(&mount_volume, "/scratch", false),
            volume_point("pgconf", "/etc/postgresql", true),
            volume_point(&named_hex, "/explicit", true),
            MountPoint {
                typ: Some("bind".to_owned()),
                source: Some("/run/desktop/mnt/host/c/src".to_owned()),
                destination: Some("/src".to_owned()),
                ..MountPoint::default()
            },
        ]);
        let image = ImageConfig {
            volumes: strings(&["/var/lib/postgresql"]),
            ..ImageConfig::default()
        };

        let spec = spec(&inspect, Some(&image)).unwrap();

        assert_eq!(
            spec.body.volumes, None,
            "every VOLUME path has a named mount",
        );
        let host = spec.body.host_config.unwrap();
        assert_eq!(
            host.binds,
            strings(&["pgconf:/etc/postgresql", &format!("{named_hex}:/explicit")]),
        );
        let volume = |name: &str, target: &str, read_only: Option<bool>| Mount {
            typ: Some(MountType::VOLUME),
            source: Some(name.to_owned()),
            target: Some(target.to_owned()),
            read_only,
            ..Mount::default()
        };
        assert_eq!(
            host.mounts.unwrap(),
            [
                Mount {
                    typ: Some(MountType::BIND),
                    source: Some(r"C:\src".to_owned()),
                    target: Some("/src".to_owned()),
                    ..Mount::default()
                },
                volume(&mount_volume, "/scratch", Some(true)),
                volume(&image_volume, "/var/lib/postgresql", None),
                volume(&cli_volume, "/cache", Some(true)),
            ],
        );
    }

    #[test]
    fn bind_sources_translate_back_to_windows_paths() {
        assert_eq!(
            translate_source("/host_mnt/c/Users/me/src").as_deref(),
            Some(r"C:\Users\me\src"),
        );
        assert_eq!(
            translate_source("/run/desktop/mnt/host/e").as_deref(),
            Some(r"E:\"),
        );
        assert_eq!(translate_source("C:/src").as_deref(), Some("C:/src"));
        assert_eq!(
            translate_source("/run/desktop/mnt/host/wsl/Ubuntu/home"),
            None,
        );
        assert_eq!(translate_source("/etc"), None);
        assert_eq!(
            translate_bind(r"C:\data:/data").as_deref(),
            Ok(r"C:\data:/data"),
        );
    }
}
