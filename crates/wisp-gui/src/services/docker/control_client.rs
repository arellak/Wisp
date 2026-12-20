use std::{collections::HashMap, time::Duration};

use bollard::{
    models::{
        ContainerCreateBody, CreateImageInfo, DeviceRequest, HostConfig, PortBinding,
        RestartPolicy as Restart, RestartPolicyNameEnum,
    },
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, PruneImagesOptionsBuilder,
        RemoveContainerOptionsBuilder, RemoveImageOptionsBuilder, StopContainerOptions,
        TagImageOptionsBuilder,
    },
};
use futures_util::StreamExt;
use tokio::time::{sleep, timeout};
use tracing::debug;

use super::{
    BollardApi,
    api::ApiError,
    control::{
        ContainerOp, DockerControl, ImageDetail, ImageLayer, NvidiaGpu, PruneReport, PruneScope,
        PullMessage, PullStream, RestartPolicy, RunSpec,
    },
};

/// A long grace period is legitimate while Docker still responds. Monitor the
/// engine independently and never retry a stop or restart whose result is unknown.
async fn wait_for_unresponsive_engine(api: &BollardApi) {
    loop {
        sleep(Duration::from_secs(30)).await;
        if !matches!(
            timeout(Duration::from_secs(5), api.docker.ping()).await,
            Ok(Ok(_)),
        ) {
            return;
        }
    }
}

impl DockerControl for BollardApi {
    async fn container(&self, id: &str, op: ContainerOp) -> Result<(), ApiError> {
        debug!(id, ?op, "Docker API: container action");
        let docker = &self.docker;
        match op {
            ContainerOp::Start => docker.start_container(id, None).await.map(drop)?,
            // Docker chooses the configured grace period. A normal read timeout can
            // expire before it, making a successful stop look like a failure (GH-314).
            ContainerOp::Stop | ContainerOp::Restart => {
                let client = self.long_requests();
                let shutdown = async {
                    if op == ContainerOp::Stop {
                        client
                            .stop_container(id, None::<StopContainerOptions>)
                            .await
                            .map(drop)
                    } else {
                        client.restart_container(id, None).await
                    }
                };
                tokio::select! {
                    biased;
                    result = shutdown => result?,
                    () = wait_for_unresponsive_engine(self) => {
                        return Err(ApiError::ShutdownUnconfirmed);
                    }
                }
            }
            ContainerOp::Pause => docker.pause_container(id).await?,
            ContainerOp::Unpause => docker.unpause_container(id).await?,
            ContainerOp::Remove { volumes } => {
                let options = RemoveContainerOptionsBuilder::new()
                    .force(true)
                    .v(volumes)
                    .build();
                docker.remove_container(id, Some(options)).await?;
            }
        }
        Ok(())
    }

    async fn remove_image(&self, reference: &str, force: bool) -> Result<(), ApiError> {
        debug!(reference, force, "Docker API: remove image");
        let options = RemoveImageOptionsBuilder::new().force(force).build();
        self.docker
            .remove_image(reference, Some(options), None)
            .await?;
        Ok(())
    }

    async fn tag_image(&self, source: &str, repository: &str, tag: &str) -> Result<(), ApiError> {
        debug!(source, repository, tag, "Docker API: tag image");
        let options = TagImageOptionsBuilder::new()
            .repo(repository)
            .tag(tag)
            .build();
        self.docker.tag_image(source, Some(options)).await?;
        Ok(())
    }

    async fn prune_images(&self, scope: PruneScope) -> Result<PruneReport, ApiError> {
        debug!(?scope, "Docker API: prune images");
        let dangling = match scope {
            PruneScope::Dangling => "true",
            PruneScope::Unused => "false",
        };
        let filters = HashMap::from([("dangling", vec![dangling])]);
        let options = PruneImagesOptionsBuilder::new().filters(&filters).build();
        let response = self.docker.prune_images(Some(options)).await?;
        Ok(PruneReport {
            deleted: response.images_deleted.map_or(0, |deleted| deleted.len()),
            reclaimed: response.space_reclaimed.unwrap_or_default(),
        })
    }

    fn pull(&self, reference: &str) -> PullStream {
        debug!(reference, "Docker API: pull image");
        let options = CreateImageOptionsBuilder::new()
            .from_image(reference)
            .build();
        let stream = self
            .docker
            .create_image(Some(options), None, None)
            .map(|message| message.map(pull_message).map_err(ApiError::from));
        Box::pin(stream)
    }

    async fn run(&self, spec: &RunSpec) -> Result<String, ApiError> {
        if spec.gpu.is_some() {
            let info = self.docker.info().await?;
            if !has_nvidia_gpu(&info) {
                return Err(ApiError::NoNvidiaRuntime);
            }
        }
        debug!(image = %spec.image, "Docker API: create and start a container");
        let mut options = CreateContainerOptionsBuilder::new();
        if let Some(name) = &spec.name {
            options = options.name(name);
        }
        let created = self
            .docker
            .create_container(Some(options.build()), create_body(spec))
            .await?;
        self.docker.start_container(&created.id, None).await?;
        Ok(created.id)
    }

    async fn inspect_image(&self, reference: &str) -> Result<ImageDetail, ApiError> {
        debug!(reference, "Docker API: inspect image");
        let (inspect, history) = tokio::try_join!(
            self.docker.inspect_image(
                reference,
                None::<bollard::query_parameters::InspectImageOptions>
            ),
            self.docker.image_history(reference),
        )?;
        let mut labels: Vec<(String, String)> = inspect
            .config
            .and_then(|config| config.labels)
            .unwrap_or_default()
            .into_iter()
            .collect();
        labels.sort();
        Ok(ImageDetail {
            id: inspect.id.unwrap_or_default(),
            layers: history
                .into_iter()
                .map(|item| ImageLayer {
                    created: item.created,
                    created_by: item.created_by,
                    size: item.size,
                })
                .collect(),
            labels,
        })
    }
}

fn pull_message(info: CreateImageInfo) -> PullMessage {
    let (current, total) = info
        .progress_detail
        .map_or((None, None), |detail| (detail.current, detail.total));
    PullMessage {
        id: info.id.filter(|id| !id.is_empty()),
        status: info.status.unwrap_or_default(),
        current,
        total,
    }
}

fn restart_name(policy: RestartPolicy) -> RestartPolicyNameEnum {
    match policy {
        RestartPolicy::No => RestartPolicyNameEnum::NO,
        RestartPolicy::Always => RestartPolicyNameEnum::ALWAYS,
        RestartPolicy::UnlessStopped => RestartPolicyNameEnum::UNLESS_STOPPED,
        RestartPolicy::OnFailure => RestartPolicyNameEnum::ON_FAILURE,
    }
}

/// The `nvidia` runtime of a configured engine, or the CDI device Wisp's agent describes when
/// WSL provides an NVIDIA GPU (GH-231).
fn has_nvidia_gpu(info: &bollard::models::SystemInfo) -> bool {
    let runtime = info
        .runtimes
        .as_ref()
        .is_some_and(|r| r.contains_key("nvidia"));
    let cdi = info.discovered_devices.iter().flatten().any(|device| {
        device.source.as_deref() == Some("cdi")
            && device.id.as_deref() == Some(wisp_engine::GPU_DEVICE)
    });
    info.os_type.as_deref() == Some("linux") && (runtime || cdi)
}

fn gpu_request(gpu: NvidiaGpu) -> DeviceRequest {
    let mut request = DeviceRequest {
        capabilities: Some(vec![vec!["gpu".into()]]),
        ..DeviceRequest::default()
    };
    match gpu {
        NvidiaGpu::All => request.count = Some(-1),
        NvidiaGpu::Index(device) => request.device_ids = Some(vec![device.to_string()]),
    }
    request
}

/// The body `docker run -d` sends for the same flags (docker/cli `parse` in `opts.go`).
pub fn create_body(spec: &RunSpec) -> ContainerCreateBody {
    let mut bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
    for port in &spec.ports {
        bindings
            .entry(port.key())
            .or_insert_with(|| Some(Vec::new()))
            .get_or_insert_with(Vec::new)
            .push(PortBinding {
                host_ip: Some(port.host_ip.clone().unwrap_or_default()),
                host_port: Some(port.host_port.map(|p| p.to_string()).unwrap_or_default()),
            });
    }
    let mut exposed: Vec<String> = bindings.keys().cloned().collect();
    exposed.sort();
    let some = |items: &[String]| (!items.is_empty()).then(|| items.to_vec());
    ContainerCreateBody {
        image: Some(spec.image.clone()),
        env: some(&spec.env),
        exposed_ports: (!exposed.is_empty()).then_some(exposed),
        volumes: some(&spec.volumes),
        host_config: Some(HostConfig {
            device_requests: spec.gpu.map(|gpu| vec![gpu_request(gpu)]),
            binds: some(&spec.binds),
            port_bindings: (!bindings.is_empty()).then_some(bindings),
            restart_policy: Some(Restart {
                name: Some(restart_name(spec.restart)),
                maximum_retry_count: Some(0),
            }),
            ..HostConfig::default()
        }),
        ..ContainerCreateBody::default()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::services::docker::control::{PortProtocol, PortSpec};

    #[test]
    fn gpu_needs_an_explicit_request_and_a_linux_gpu() {
        let mut info = bollard::models::SystemInfo {
            os_type: Some("linux".into()),
            ..Default::default()
        };
        assert!(!has_nvidia_gpu(&info));
        info.runtimes = Some(HashMap::from([("nvidia".into(), Default::default())]));
        assert!(has_nvidia_gpu(&info));
        info.runtimes = None;
        info.discovered_devices = Some(vec![bollard::models::DeviceInfo {
            source: Some("cdi".into()),
            id: Some("vendor.com/fpga=0".into()),
        }]);
        assert!(!has_nvidia_gpu(&info));
        info.discovered_devices = Some(vec![bollard::models::DeviceInfo {
            source: Some("cdi".into()),
            id: Some("nvidia.com/gpu=all".into()),
        }]);
        assert!(has_nvidia_gpu(&info));
        info.os_type = Some("windows".into());
        assert!(!has_nvidia_gpu(&info));
        let host = |gpu| {
            create_body(&RunSpec {
                gpu,
                ..Default::default()
            })
            .host_config
            .unwrap()
        };
        assert!(host(None).device_requests.is_none());
        assert!(host(None).runtime.is_none());
        let all = host(Some(NvidiaGpu::All));
        assert!(all.runtime.is_none());
        let request = &all.device_requests.unwrap()[0];
        assert_eq!(request.count, Some(-1));
        assert!(request.device_ids.is_none());
        let one = host(Some(NvidiaGpu::Index(2)));
        let request = &one.device_requests.unwrap()[0];
        assert_eq!(request.count, None);
        assert_eq!(request.device_ids.as_ref().unwrap(), &["2"]);
    }

    #[test]
    fn the_body_matches_what_the_cli_sends() {
        let spec = RunSpec {
            gpu: None,
            image: "nginx:1.27".to_owned(),
            name: Some("web".to_owned()),
            ports: vec![
                PortSpec {
                    host_ip: None,
                    host_port: Some(8080),
                    container_port: 80,
                    protocol: PortProtocol::Tcp,
                },
                PortSpec {
                    host_ip: Some("127.0.0.1".to_owned()),
                    host_port: Some(8443),
                    container_port: 443,
                    protocol: PortProtocol::Tcp,
                },
                PortSpec {
                    host_ip: None,
                    host_port: None,
                    container_port: 53,
                    protocol: PortProtocol::Udp,
                },
            ],
            env: vec!["A=b".to_owned()],
            binds: vec!["data:/data".to_owned()],
            volumes: vec!["/cache".to_owned()],
            restart: RestartPolicy::UnlessStopped,
        };
        let body = serde_json::to_value(create_body(&spec)).unwrap();
        assert_eq!(body["Image"], "nginx:1.27");
        assert_eq!(body["Env"], json!(["A=b"]));
        assert_eq!(
            body["ExposedPorts"],
            json!({"80/tcp": {}, "443/tcp": {}, "53/udp": {}}),
        );
        assert_eq!(body["Volumes"], json!({"/cache": {}}));
        let host = &body["HostConfig"];
        assert_eq!(host["Binds"], json!(["data:/data"]));
        assert_eq!(
            host["PortBindings"],
            json!({
                "80/tcp": [{"HostIp": "", "HostPort": "8080"}],
                "443/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8443"}],
                "53/udp": [{"HostIp": "", "HostPort": ""}],
            }),
        );
        assert_eq!(
            host["RestartPolicy"],
            json!({"Name": "unless-stopped", "MaximumRetryCount": 0}),
        );
    }
}
