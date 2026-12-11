//! `GET /system/df` summed up the way `docker system df` does.

use serde::Deserialize;
use wisp_core::disk::{DockerUsage, UsageRow};

/// Engine 29 still answers this API version with the per-object lists summed up below.
pub const SYSTEM_DF_PATH: &str = "/v1.44/system/df";

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub struct SystemDf {
    layers_size: i64,
    images: Option<Vec<Image>>,
    containers: Option<Vec<Container>>,
    volumes: Option<Vec<Volume>>,
    build_cache: Option<Vec<BuildCache>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Image {
    containers: i64,
    size: i64,
    shared_size: i64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Container {
    state: String,
    size_rw: i64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Volume {
    usage_data: Option<VolumeUsage>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct VolumeUsage {
    size: i64,
    ref_count: i64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct BuildCache {
    size: i64,
    in_use: bool,
    shared: bool,
}

/// Docker uses -1 for "not computed".
fn bytes(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn count(items: usize) -> u64 {
    u64::try_from(items).unwrap_or(u64::MAX)
}

impl SystemDf {
    pub fn summarize(&self) -> DockerUsage {
        DockerUsage {
            images: self.images(),
            containers: self.containers(),
            volumes: self.volumes(),
            build_cache: self.build_cache(),
        }
    }

    fn images(&self) -> UsageRow {
        let images = self.images.as_deref().unwrap_or_default();
        let active: Vec<&Image> = images.iter().filter(|i| i.containers > 0).collect();
        let used: u64 = active
            .iter()
            .filter(|i| i.size >= 0 && i.shared_size >= 0)
            .map(|i| bytes(i.size - i.shared_size))
            .sum();
        let size = bytes(self.layers_size);
        UsageRow {
            total: count(images.len()),
            active: count(active.len()),
            size_bytes: size,
            reclaimable_bytes: size.saturating_sub(used),
        }
    }

    fn containers(&self) -> UsageRow {
        let containers = self.containers.as_deref().unwrap_or_default();
        let running = |c: &&Container| c.state == "running";
        UsageRow {
            total: count(containers.len()),
            active: count(containers.iter().filter(running).count()),
            size_bytes: containers.iter().map(|c| bytes(c.size_rw)).sum(),
            reclaimable_bytes: containers
                .iter()
                .filter(|c| !running(c))
                .map(|c| bytes(c.size_rw))
                .sum(),
        }
    }

    fn volumes(&self) -> UsageRow {
        let volumes = self.volumes.as_deref().unwrap_or_default();
        let usage: Vec<&VolumeUsage> = volumes
            .iter()
            .filter_map(|v| v.usage_data.as_ref())
            .collect();
        UsageRow {
            total: count(volumes.len()),
            active: count(usage.iter().filter(|u| u.ref_count > 0).count()),
            size_bytes: usage.iter().map(|u| bytes(u.size)).sum(),
            reclaimable_bytes: usage
                .iter()
                .filter(|u| u.ref_count == 0)
                .map(|u| bytes(u.size))
                .sum(),
        }
    }

    fn build_cache(&self) -> UsageRow {
        let records = self.build_cache.as_deref().unwrap_or_default();
        let own = || records.iter().filter(|r| !r.shared);
        UsageRow {
            total: count(records.len()),
            active: count(records.iter().filter(|r| r.in_use).count()),
            size_bytes: own().map(|r| bytes(r.size)).sum(),
            reclaimable_bytes: own().filter(|r| !r.in_use).map(|r| bytes(r.size)).sum(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape of Engine 29's `GET /v1.44/system/df`, cut down to the fields Wisp reads.
    const CAPTURE: &str = r#"{
        "LayersSize": 1092588,
        "Images": [
            {"Id": "sha256:a", "Containers": 1, "Size": 600000, "SharedSize": 100000, "RepoTags": ["alpine:latest"]},
            {"Id": "sha256:b", "Containers": 0, "Size": 592588, "SharedSize": 100000, "RepoTags": ["busybox:latest"]}
        ],
        "Containers": [
            {"Id": "c1", "State": "running", "SizeRw": 4096},
            {"Id": "c2", "State": "exited", "SizeRw": 8192},
            {"Id": "c3", "State": "created", "SizeRw": -1}
        ],
        "Volumes": [
            {"Name": "data", "UsageData": {"Size": 2048, "RefCount": 1}},
            {"Name": "old", "UsageData": {"Size": 1024, "RefCount": 0}},
            {"Name": "unknown", "UsageData": {"Size": -1, "RefCount": -1}}
        ],
        "BuildCache": [
            {"ID": "x", "Size": 300, "InUse": false, "Shared": false},
            {"ID": "y", "Size": 200, "InUse": true, "Shared": false},
            {"ID": "z", "Size": 100, "InUse": false, "Shared": true}
        ]
    }"#;

    #[test]
    fn sums_up_like_docker_system_df() {
        let df: SystemDf = serde_json::from_str(CAPTURE).unwrap();
        let usage = df.summarize();
        assert_eq!(
            usage.images,
            UsageRow {
                total: 2,
                active: 1,
                size_bytes: 1_092_588,
                reclaimable_bytes: 1_092_588 - 500_000,
            },
        );
        assert_eq!(
            usage.containers,
            UsageRow {
                total: 3,
                active: 1,
                size_bytes: 12_288,
                reclaimable_bytes: 8192,
            },
        );
        assert_eq!(
            usage.volumes,
            UsageRow {
                total: 3,
                active: 1,
                size_bytes: 3072,
                reclaimable_bytes: 1024,
            },
        );
        assert_eq!(
            usage.build_cache,
            UsageRow {
                total: 3,
                active: 1,
                size_bytes: 500,
                reclaimable_bytes: 300,
            },
        );
        assert_eq!(usage.reclaimable_bytes(), 592_588 + 8192 + 1024 + 300);
    }

    #[test]
    fn an_empty_engine_has_null_lists() {
        let df: SystemDf = serde_json::from_str(
            r#"{"LayersSize":0,"Images":[],"Containers":[],"Volumes":[],"BuildCache":null}"#,
        )
        .unwrap();
        assert_eq!(df.summarize(), DockerUsage::default());
    }
}
