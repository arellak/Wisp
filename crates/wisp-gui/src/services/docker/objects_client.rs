use std::collections::HashMap;

use bollard::{
    models::{Ipam, IpamConfig, NetworkCreateRequest, VolumeCreateRequest},
    query_parameters::{
        DataUsageOptionsBuilder, InspectNetworkOptions, PruneNetworksOptions,
        PruneVolumesOptionsBuilder, RemoveVolumeOptions,
    },
};
use tracing::debug;

use super::{
    BollardApi,
    api::ApiError,
    client::subnets,
    control::PruneReport,
    objects::{
        DockerObjects, IpamPool, NetworkDetail, NetworkEndpoint, NetworkSpec, VolumeDetail,
        VolumePrune, VolumeSpec,
    },
};

fn sorted(map: Option<HashMap<String, String>>) -> Vec<(String, String)> {
    let mut items: Vec<(String, String)> = map.unwrap_or_default().into_iter().collect();
    items.sort();
    items
}

fn labels(labels: &[(String, String)]) -> Option<HashMap<String, String>> {
    (!labels.is_empty()).then(|| labels.iter().cloned().collect())
}

/// `VolumeUsage.Items` of `/system/df?type=volume&verbose=1`, as the engine's API version
/// shapes it.
pub fn df_volume_sizes(items: &[serde_json::Value]) -> Vec<(String, i64)> {
    items
        .iter()
        .filter_map(|item| {
            let name = item.get("Name")?.as_str()?;
            let size = item.get("UsageData")?.get("Size")?.as_i64()?;
            Some((name.to_owned(), size))
        })
        .collect()
}

impl DockerObjects for BollardApi {
    async fn create_volume(&self, spec: &VolumeSpec) -> Result<(), ApiError> {
        debug!(name = %spec.name, "Docker API: create volume");
        self.docker
            .create_volume(VolumeCreateRequest {
                name: Some(spec.name.clone()),
                driver: Some(spec.driver.clone()),
                labels: labels(&spec.labels),
                ..VolumeCreateRequest::default()
            })
            .await?;
        Ok(())
    }

    async fn remove_volume(&self, name: &str) -> Result<(), ApiError> {
        debug!(name, "Docker API: remove volume");
        self.docker
            .remove_volume(name, None::<RemoveVolumeOptions>)
            .await?;
        Ok(())
    }

    async fn prune_volumes(&self, scope: VolumePrune) -> Result<PruneReport, ApiError> {
        debug!(?scope, "Docker API: prune volumes");
        let mut options = PruneVolumesOptionsBuilder::new();
        if scope == VolumePrune::All {
            options = options.filters(&HashMap::from([("all", vec!["true"])]));
        }
        let response = self
            .long_requests()
            .prune_volumes(Some(options.build()))
            .await?;
        Ok(PruneReport {
            deleted: response.volumes_deleted.map_or(0, |deleted| deleted.len()),
            reclaimed: response.space_reclaimed.unwrap_or_default(),
        })
    }

    async fn volume_sizes(&self) -> Result<Vec<(String, i64)>, ApiError> {
        debug!("Docker API: system df for volumes");
        // bollard cannot URL-encode the `type` list, so the engine measures everything.
        let options = DataUsageOptionsBuilder::new().verbose(true).build();
        let usage = self.long_requests().df(Some(options)).await?;
        Ok(usage
            .volume_usage
            .and_then(|volumes| volumes.items)
            .map(|items| df_volume_sizes(&items))
            .unwrap_or_default())
    }

    async fn inspect_volume(&self, name: &str) -> Result<VolumeDetail, ApiError> {
        debug!(name, "Docker API: inspect volume");
        let volume = self.docker.inspect_volume(name).await?;
        Ok(VolumeDetail {
            name: volume.name,
            driver: volume.driver,
            mountpoint: volume.mountpoint,
            scope: volume
                .scope
                .map(|scope| scope.to_string())
                .unwrap_or_default(),
            created: volume
                .created_at
                .map(|created| created.to_string())
                .unwrap_or_default(),
            labels: sorted(Some(volume.labels)),
            options: sorted(Some(volume.options)),
        })
    }

    async fn clone_volume(&self, source: &str, target: &str) -> Result<u64, ApiError> {
        self.archive().clone_volume(source, target).await
    }

    async fn empty_volume(&self, name: &str, created: &str) -> Result<(), ApiError> {
        self.archive().empty_volume(name, created).await
    }

    async fn export_volume(
        &self,
        name: &str,
        path: &std::path::Path,
        replace: bool,
    ) -> Result<u64, ApiError> {
        self.archive().export(name, path, replace).await
    }

    async fn import_volume(&self, name: &str, path: &std::path::Path) -> Result<u64, ApiError> {
        self.archive().import(name, path).await
    }

    async fn create_network(&self, spec: &NetworkSpec) -> Result<(), ApiError> {
        debug!(name = %spec.name, "Docker API: create network");
        let ipam = spec.subnet.as_ref().map(|subnet| Ipam {
            driver: Some("default".to_owned()),
            config: Some(vec![IpamConfig {
                subnet: Some(subnet.clone()),
                gateway: spec.gateway.clone(),
                ..IpamConfig::default()
            }]),
            options: None,
        });
        self.docker
            .create_network(NetworkCreateRequest {
                name: spec.name.clone(),
                driver: Some("bridge".to_owned()),
                internal: Some(spec.internal),
                ipam,
                labels: labels(&spec.labels),
                ..NetworkCreateRequest::default()
            })
            .await?;
        Ok(())
    }

    async fn remove_network(&self, id: &str) -> Result<(), ApiError> {
        debug!(id, "Docker API: remove network");
        self.docker.remove_network(id).await?;
        Ok(())
    }

    async fn prune_networks(&self) -> Result<usize, ApiError> {
        debug!("Docker API: prune networks");
        let response = self
            .docker
            .prune_networks(None::<PruneNetworksOptions>)
            .await?;
        Ok(response.networks_deleted.map_or(0, |deleted| deleted.len()))
    }

    async fn inspect_network(&self, id: &str) -> Result<NetworkDetail, ApiError> {
        debug!(id, "Docker API: inspect network");
        let network = self
            .docker
            .inspect_network(id, None::<InspectNetworkOptions>)
            .await?;
        let subnets = subnets(network.ipam.as_ref());
        let mut pools: Vec<IpamPool> = network
            .ipam
            .and_then(|ipam| ipam.config)
            .unwrap_or_default()
            .into_iter()
            .map(|config| IpamPool {
                subnet: config.subnet.unwrap_or_default(),
                gateway: config.gateway.unwrap_or_default(),
            })
            .filter(|pool| !pool.subnet.is_empty() || !pool.gateway.is_empty())
            .collect();
        pools.sort_by_key(|pool| subnets.iter().position(|s| *s == pool.subnet));
        let mut endpoints: Vec<NetworkEndpoint> = network
            .containers
            .unwrap_or_default()
            .into_iter()
            .map(|(id, endpoint)| NetworkEndpoint {
                container: endpoint.name.unwrap_or(id),
                ipv4: endpoint.ipv4_address.unwrap_or_default(),
                ipv6: endpoint.ipv6_address.unwrap_or_default(),
            })
            .collect();
        endpoints.sort_by(|a, b| a.container.cmp(&b.container));
        Ok(NetworkDetail {
            id: network.id.unwrap_or_default(),
            name: network.name.unwrap_or_default(),
            driver: network.driver.unwrap_or_default(),
            scope: network.scope.unwrap_or_default(),
            created: network
                .created
                .map(|created| created.to_string())
                .unwrap_or_default(),
            internal: network.internal.unwrap_or_default(),
            attachable: network.attachable.unwrap_or_default(),
            ipv6: network.enable_ipv6.unwrap_or_default(),
            pools,
            labels: sorted(network.labels),
            endpoints,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn df_items_without_a_size_are_skipped() {
        let items = [
            json!({"Name": "data", "UsageData": {"Size": 4096, "RefCount": 1}}),
            json!({"Name": "remote", "UsageData": {"Size": -1, "RefCount": -1}}),
            json!({"Name": "odd"}),
        ];
        assert_eq!(
            df_volume_sizes(&items),
            [("data".to_owned(), 4096), ("remote".to_owned(), -1)],
        );
    }
}
