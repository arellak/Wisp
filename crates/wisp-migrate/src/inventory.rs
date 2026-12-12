//! What one engine holds, reduced to the fields the plan needs.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::containers::Recreation;

pub const COMPOSE_PROJECT: &str = "com.docker.compose.project";
pub const COMPOSE_WORKING_DIR: &str = "com.docker.compose.project.working_dir";
pub const COMPOSE_CONFIG_FILES: &str = "com.docker.compose.project.config_files";
const ANONYMOUS_VOLUME: &str = "com.docker.volume.anonymous";
const DESKTOP_EXTENSION: &str = "com.docker.desktop.extension";
const NONE_TAG: &str = "<none>:<none>";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EngineInfo {
    pub id: String,
    pub name: String,
    pub operating_system: String,
    pub os_type: String,
    pub server_version: String,
    /// The engine's own API version, such as `1.43` for Docker Desktop 4.26.
    pub api_version: String,
    /// Go's name for the engine's CPU architecture, such as `amd64`.
    pub arch: String,
    /// Images live in containerd's store, so their IDs are manifest digests (GH-55, 5.2).
    pub containerd_store: bool,
}

impl EngineInfo {
    pub fn is_docker_desktop(&self) -> bool {
        self.operating_system == "Docker Desktop"
            || self
                .operating_system
                .strip_prefix("Docker Desktop (")
                .and_then(|suffix| suffix.strip_suffix(')'))
                .is_some_and(|suffix| !suffix.trim().is_empty() && !suffix.contains(['(', ')']))
    }

    pub fn api_at_least(&self, major: u32, minor: u32) -> bool {
        let mut parts = self.api_version.split('.').map(str::parse::<u32>);
        match (parts.next(), parts.next()) {
            (Some(Ok(have_major)), Some(Ok(have_minor))) => {
                (have_major, have_minor) >= (major, minor)
            }
            _ => false,
        }
    }

    /// The OCI platform JSON that `GET /images/get?platform=` takes.
    pub fn platform_json(&self) -> String {
        serde_json::json!({"os": "linux", "architecture": self.arch}).to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Image {
    pub id: String,
    pub repo_tags: Vec<String>,
    pub repo_digests: Vec<String>,
    pub size: u64,
    #[serde(skip)]
    pub labels: BTreeMap<String, String>,
}

impl Image {
    pub fn tags(&self) -> impl Iterator<Item = &str> {
        self.repo_tags
            .iter()
            .map(String::as_str)
            .filter(|tag| *tag != NONE_TAG && !tag.ends_with(":<none>"))
    }

    pub fn is_dangling(&self) -> bool {
        self.tags().next().is_none()
    }

    /// Docker Desktop's extensions and helper images, which only make sense inside it.
    pub fn is_desktop_system(&self) -> bool {
        self.tags().any(|tag| tag.starts_with("docker/desktop-"))
            || self.labels.keys().any(|k| k.starts_with(DESKTOP_EXTENSION))
    }

    pub fn short_id(&self) -> &str {
        let hex = self.id.strip_prefix("sha256:").unwrap_or(&self.id);
        hex.get(..12).unwrap_or(hex)
    }

    /// The first tag, else the short ID.
    pub fn display_name(&self) -> String {
        self.tags()
            .next()
            .map_or_else(|| self.short_id().to_owned(), str::to_owned)
    }

    /// `alpine` names `alpine:latest`; IDs match with or without `sha256:` and as a prefix of
    /// at least 12 hex digits.
    pub fn matches(&self, reference: &str) -> bool {
        let hex = self.id.strip_prefix("sha256:").unwrap_or(&self.id);
        let wanted = reference.strip_prefix("sha256:").unwrap_or(reference);
        if wanted.len() >= 12 && hex.starts_with(wanted) {
            return true;
        }
        let tagged = if reference
            .rsplit('/')
            .next()
            .is_some_and(|last| last.contains(':'))
        {
            reference.to_owned()
        } else {
            format!("{reference}:latest")
        };
        self.tags().any(|tag| tag == tagged)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Volume {
    pub name: String,
    pub driver: String,
    pub labels: BTreeMap<String, String>,
    pub options: BTreeMap<String, String>,
    /// From `/system/df`; `None` when the engine did not report it.
    pub size: Option<u64>,
    /// Tells a volume apart from a later one of the same name.
    pub created_at: Option<String>,
}

/// The 64 hex digits moby names an anonymous volume with.
pub fn is_anonymous_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Volume {
    pub fn is_anonymous(&self) -> bool {
        self.labels.contains_key(ANONYMOUS_VOLUME) || is_anonymous_name(&self.name)
    }

    /// A `local` volume with mount options is a bind or network mount, not data in the engine.
    pub fn mount_device(&self) -> Option<&str> {
        if self.options.is_empty() {
            return None;
        }
        Some(
            self.options
                .get("device")
                .or_else(|| self.options.get("type"))
                .map_or("mount options", String::as_str),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub running: bool,
    pub volumes: Vec<String>,
    #[serde(skip)]
    pub labels: BTreeMap<String, String>,
    /// Read for standalone containers only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recreation: Option<Recreation>,
}

impl Container {
    /// Neither part of a compose project nor of Docker Desktop itself.
    pub fn is_standalone(&self) -> bool {
        self.compose_project().is_none() && !self.is_desktop_system()
    }

    pub fn compose_project(&self) -> Option<&str> {
        self.labels.get(COMPOSE_PROJECT).map(String::as_str)
    }

    pub fn is_desktop_system(&self) -> bool {
        self.name.starts_with("k8s_")
            || self
                .labels
                .keys()
                .any(|k| k.starts_with(DESKTOP_EXTENSION) || k.starts_with("io.kubernetes."))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Inventory {
    pub info: EngineInfo,
    pub images: Vec<Image>,
    pub volumes: Vec<Volume>,
    pub containers: Vec<Container>,
}

impl Inventory {
    pub fn image(&self, id: &str) -> Option<&Image> {
        self.images.iter().find(|image| image.id == id)
    }

    pub fn image_with_tag(&self, tag: &str) -> Option<&Image> {
        self.images
            .iter()
            .find(|image| image.tags().any(|t| t == tag))
    }

    pub fn volume(&self, name: &str) -> Option<&Volume> {
        self.volumes.iter().find(|volume| volume.name == name)
    }

    pub fn running_users(&self, volume: &str) -> Vec<String> {
        self.containers
            .iter()
            .filter(|c| c.running && c.volumes.iter().any(|v| v == volume))
            .map(|c| c.name.clone())
            .collect()
    }

    /// Images by size, smallest first: candidates for helper containers that never start.
    pub fn images_by_size(&self) -> Vec<&Image> {
        let mut images: Vec<&Image> = self.images.iter().collect();
        images.sort_by_key(|image| image.size);
        images
    }
}

/// Volume sizes from `GET /system/df?type=volume`: `Volumes` up to API 1.51,
/// `VolumeUsage.Items` from 1.52.
pub fn volume_sizes(df: &serde_json::Value) -> BTreeMap<String, u64> {
    let legacy = df.get("Volumes").and_then(serde_json::Value::as_array);
    let current = df
        .get("VolumeUsage")
        .and_then(|usage| usage.get("Items"))
        .and_then(serde_json::Value::as_array);
    legacy
        .into_iter()
        .chain(current)
        .flatten()
        .filter_map(|volume| {
            let name = volume.get("Name")?.as_str()?;
            let size = volume.get("UsageData")?.get("Size")?.as_i64()?;
            Some((name.to_owned(), u64::try_from(size).ok()?))
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    pub fn image(id: &str, tags: &[&str], size: u64) -> Image {
        Image {
            id: format!("sha256:{id}"),
            repo_tags: tags.iter().map(|t| (*t).to_owned()).collect(),
            repo_digests: Vec::new(),
            size,
            labels: BTreeMap::new(),
        }
    }

    pub fn volume(name: &str, size: u64) -> Volume {
        Volume {
            name: name.to_owned(),
            driver: "local".to_owned(),
            labels: BTreeMap::new(),
            options: BTreeMap::new(),
            size: Some(size),
            created_at: Some("2026-12-01T10:00:00Z".to_owned()),
        }
    }

    #[test]
    fn image_references_match_tags_and_ids() {
        let id = "a".repeat(64);
        let alpine = image(&id, &["alpine:latest", "alpine:3.21"], 8);
        assert!(alpine.matches("alpine"));
        assert!(alpine.matches("alpine:3.21"));
        assert!(!alpine.matches("alpine:3.20"));
        assert!(alpine.matches(&"a".repeat(12)));
        assert!(alpine.matches(&format!("sha256:{id}")));
        assert!(!alpine.matches("aaaa"));
        let registry = image(&"b".repeat(64), &["localhost:5000/app:latest"], 1);
        assert!(registry.matches("localhost:5000/app"));
        assert_eq!(alpine.short_id(), "aaaaaaaaaaaa");
    }

    #[test]
    fn dangling_and_desktop_images_are_recognized() {
        assert!(image("c", &["<none>:<none>"], 1).is_dangling());
        assert!(image("c", &[], 1).is_dangling());
        assert!(!image("c", &["x:1"], 1).is_dangling());
        assert!(image("d", &["docker/desktop-kubernetes:v1"], 1).is_desktop_system());
        let mut extension = image("e", &["vendor/ext:1"], 1);
        extension.labels.insert(
            "com.docker.desktop.extension.api.version".to_owned(),
            "1".to_owned(),
        );
        assert!(extension.is_desktop_system());
    }

    #[test]
    fn anonymous_and_bind_volumes_are_recognized() {
        assert!(volume(&"f".repeat(64), 0).is_anonymous());
        assert!(!volume("pgdata", 0).is_anonymous());
        let mut bind = volume("src", 0);
        assert_eq!(bind.mount_device(), None);
        bind.options.insert("o".to_owned(), "bind".to_owned());
        bind.options.insert(
            "device".to_owned(),
            "/run/desktop/mnt/host/c/src".to_owned(),
        );
        assert_eq!(bind.mount_device(), Some("/run/desktop/mnt/host/c/src"));
    }

    #[test]
    fn api_versions_compare_numerically() {
        let mut info = EngineInfo {
            id: String::new(),
            name: String::new(),
            operating_system: String::new(),
            os_type: "linux".to_owned(),
            server_version: String::new(),
            api_version: "1.43".to_owned(),
            arch: "amd64".to_owned(),
            containerd_store: true,
        };
        assert!(!info.api_at_least(1, 48));
        info.api_version = "1.100".to_owned();
        assert!(info.api_at_least(1, 48));
        info.api_version = "garbage".to_owned();
        assert!(!info.api_at_least(1, 0));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&info.platform_json()).unwrap(),
            json!({"os": "linux", "architecture": "amd64"}),
        );
    }

    #[test]
    fn volume_sizes_read_both_df_shapes() {
        let legacy = json!({"Volumes": [
            {"Name": "a", "UsageData": {"Size": 10, "RefCount": 0}},
            {"Name": "b", "UsageData": {"Size": -1, "RefCount": -1}},
        ]});
        assert_eq!(
            volume_sizes(&legacy),
            BTreeMap::from([("a".to_owned(), 10)]),
        );
        let current = json!({"VolumeUsage": {"TotalSize": 5, "Items": [
            {"Name": "c", "UsageData": {"Size": 5, "RefCount": 1}},
        ]}});
        assert_eq!(
            volume_sizes(&current),
            BTreeMap::from([("c".to_owned(), 5)]),
        );
    }
}
