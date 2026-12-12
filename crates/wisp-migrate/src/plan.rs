//! What a run will do with every image and volume, computed from both inventories and the
//! state of earlier runs. Pure, so `--dry-run` shows exactly what the run then does.

use std::{collections::BTreeSet, fmt};

use serde::Serialize;

use crate::{
    containers::{ContainerSkip, ContainerWarning, Recreation},
    error::MigrateError,
    inventory::{
        COMPOSE_CONFIG_FILES, COMPOSE_PROJECT, COMPOSE_WORKING_DIR, Container, EngineInfo, Image,
        Inventory, Volume,
    },
    state::{ItemStatus, MigrationState},
};

/// Which objects the user wants; names given explicitly override the dangling and anonymous
/// defaults.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Scope {
    #[default]
    All,
    Nothing,
    Only(BTreeSet<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub images: Scope,
    pub volumes: Scope,
    /// Standalone containers to recreate, stopped, on the target. Nothing unless asked for.
    pub containers: Scope,
    pub include_dangling: bool,
    pub include_anonymous: bool,
    /// Volumes that running source containers use and are copied all the same; the copy may
    /// be inconsistent. A container that needs one does not approve it (GH-186).
    pub in_use: Scope,
    /// Replace volumes that already exist on the target, and move tags the target gives to
    /// another image.
    pub overwrite: bool,
}

impl Default for Selection {
    fn default() -> Self {
        Self {
            images: Scope::All,
            volumes: Scope::All,
            containers: Scope::Nothing,
            include_dangling: false,
            include_anonymous: false,
            in_use: Scope::Nothing,
            overwrite: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ImageAction {
    Copy,
    /// The image is on the target, only these tags are missing.
    Tag {
        tags: Vec<String>,
    },
    Skip {
        reason: ImageSkip,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageSkip {
    NotSelected,
    Dangling,
    DesktopSystem,
    OnTarget,
    /// Loading or tagging would move these tags away from another image on the target.
    TagTaken {
        tags: Vec<String>,
    },
}

impl fmt::Display for ImageSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSelected => f.write_str("not selected"),
            Self::Dangling => {
                f.write_str("dangling (untagged); pass --include-dangling to copy it")
            }
            Self::DesktopSystem => f.write_str("belongs to Docker Desktop itself"),
            Self::OnTarget => f.write_str("already on Wisp"),
            Self::TagTaken { tags } => write!(
                f,
                "Wisp has {} on another image; pass --overwrite to move the tag",
                tags.join(", "),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImagePlan {
    pub image: Image,
    #[serde(flatten)]
    pub action: ImageAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum VolumeAction {
    Copy,
    /// Remove the target volume, then copy: `--overwrite`, or a copy an earlier run left
    /// unfinished.
    Replace {
        resume: bool,
    },
    Skip {
        reason: VolumeSkip,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VolumeSkip {
    NotSelected,
    Anonymous,
    Driver {
        driver: String,
    },
    MountBacked {
        device: String,
    },
    InUse {
        containers: Vec<String>,
    },
    /// The source has no image for a helper container, and the migration never adds one.
    NoSourceImage,
    ExistsOnTarget,
    AlreadyMigrated,
}

impl fmt::Display for VolumeSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSelected => f.write_str("not selected"),
            Self::Anonymous => f.write_str("anonymous volume; pass --include-anonymous to copy it"),
            Self::Driver { driver } => {
                write!(f, "driver {driver} keeps its data outside the engine")
            }
            Self::MountBacked { device } => write!(
                f,
                "mounts {device} instead of holding data; create it on Wisp by hand",
            ),
            Self::InUse { containers } => write!(
                f,
                "in use by running container {}; stop it, or pass --include-in-use",
                containers.join(", "),
            ),
            Self::NoSourceImage => f.write_str(
                "the source has no image to read it through, and the migration never adds one \
                 there; pull any small image on it (`docker pull busybox`) and run again",
            ),
            Self::ExistsOnTarget => {
                f.write_str("a volume of this name exists on Wisp; pass --overwrite to replace it")
            }
            Self::AlreadyMigrated => f.write_str("already migrated"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumePlan {
    pub volume: Volume,
    #[serde(flatten)]
    pub action: VolumeAction,
    /// Running source containers that use the volume while it is copied.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub in_use_by: Vec<String>,
    /// Containers this run recreates that mount the volume. Their anonymous volumes join
    /// the plan without `--include-anonymous` (GH-170).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub used_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComposeProject {
    pub name: String,
    pub working_dir: Option<String>,
    pub config_files: Option<String>,
    pub containers: Vec<String>,
}

impl ComposeProject {
    /// The command that recreates the project on Wisp.
    pub fn up_command(&self) -> String {
        let mut command = format!("docker compose -p {}", self.name);
        for file in self.config_files.iter().flat_map(|files| files.split(',')) {
            command.push_str(&format!(" -f \"{}\"", file.trim()));
        }
        command.push_str(" up -d");
        command
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanWarning {
    NotDockerDesktop {
        operating_system: String,
    },
    ContainerdStore,
    /// Below API 1.48 `/images/get` cannot pick one platform of a multi-platform image.
    NoPlatformSelection {
        api_version: String,
    },
    VolumeInUse {
        volume: String,
        containers: Vec<String>,
    },
}

impl fmt::Display for PlanWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotDockerDesktop { operating_system } => write!(
                f,
                "the source is not Docker Desktop but \"{operating_system}\"; it is migrated all the same",
            ),
            Self::ContainerdStore => f.write_str(
                "the source keeps images in containerd's store, so image IDs differ on Wisp; \
                 images already on Wisp are matched by tag and digest",
            ),
            Self::NoPlatformSelection { api_version } => write!(
                f,
                "the source speaks API {api_version}, too old to export one platform of a \
                 multi-platform image; such images fail when other platforms are missing \
                 locally",
            ),
            Self::VolumeInUse { volume, containers } => write!(
                f,
                "volume {volume} is in use by running container {}; its copy may be \
                 inconsistent (databases in particular)",
                containers.join(", "),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ContainerAction {
    /// Create a stopped copy under `name`.
    Recreate {
        name: String,
        warnings: Vec<ContainerWarning>,
        /// `--overwrite`: the ID of a stopped copy an earlier run created without the
        /// container's data, removed first. Its volumes stay on the target.
        #[serde(skip_serializing_if = "Option::is_none")]
        replaces: Option<String>,
    },
    Skip {
        reason: ContainerSkip,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContainerPlan {
    pub container: Container,
    pub action: ContainerAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub source: EngineInfo,
    pub target: EngineInfo,
    pub images: Vec<ImagePlan>,
    pub volumes: Vec<VolumePlan>,
    /// Standalone containers; only selected ones are recreated.
    pub containers: Vec<ContainerPlan>,
    pub compose_projects: Vec<ComposeProject>,
    pub warnings: Vec<PlanWarning>,
    /// `--overwrite`: the run may also move tags it finds taken only after planning.
    pub overwrite: bool,
}

impl Plan {
    pub fn compute(
        source: &Inventory,
        target: &Inventory,
        state: &MigrationState,
        selection: &Selection,
    ) -> Result<Self, MigrateError> {
        if source.info.id == target.info.id {
            return Err(MigrateError::SameEngine {
                id: source.info.id.clone(),
            });
        }
        if !source.info.os_type.eq_ignore_ascii_case("linux") {
            return Err(MigrateError::NotLinux {
                os_type: source.info.os_type.clone(),
            });
        }
        let mut warnings = Vec::new();
        if !source.info.is_docker_desktop() {
            warnings.push(PlanWarning::NotDockerDesktop {
                operating_system: source.info.operating_system.clone(),
            });
        }
        if source.info.containerd_store {
            warnings.push(PlanWarning::ContainerdStore);
            if !source.info.api_at_least(1, 48) {
                warnings.push(PlanWarning::NoPlatformSelection {
                    api_version: source.info.api_version.clone(),
                });
            }
        }
        let mut images: Vec<ImagePlan> = source
            .images
            .iter()
            .map(|image| ImagePlan {
                image: image.clone(),
                action: image_action(image, source, target, state, selection),
            })
            .collect();
        images.sort_by_key(|plan| plan.image.display_name());
        let user_containers = source.containers.iter().filter(|c| !c.is_desktop_system());
        let (composed, standalone): (Vec<&Container>, Vec<&Container>) =
            user_containers.partition(|c| c.compose_project().is_some());
        let mut containers: Vec<ContainerPlan> = standalone
            .into_iter()
            .map(|container| ContainerPlan {
                action: container_action(container, target, state, selection),
                container: container.clone(),
            })
            .collect();
        let volumes = loop {
            let volumes = volume_plans(source, target, state, selection, &containers);
            let mut dropped = false;
            for plan in &mut containers {
                if !matches!(plan.action, ContainerAction::Recreate { .. }) {
                    continue;
                }
                if let Some(reason) = volume_not_copied(&plan.container, &volumes, target) {
                    plan.action = ContainerAction::Skip { reason };
                    dropped = true;
                }
            }
            if !dropped {
                break volumes;
            }
        };
        warnings.extend(
            volumes
                .iter()
                .filter(|plan| !plan.in_use_by.is_empty())
                .map(|plan| PlanWarning::VolumeInUse {
                    volume: plan.volume.name.clone(),
                    containers: plan.in_use_by.clone(),
                }),
        );
        Ok(Self {
            source: source.info.clone(),
            target: target.info.clone(),
            images,
            volumes,
            containers,
            compose_projects: compose_projects(&composed),
            warnings,
            overwrite: selection.overwrite,
        })
    }

    pub fn images_to_copy(&self) -> impl Iterator<Item = &ImagePlan> {
        self.images
            .iter()
            .filter(|plan| plan.action == ImageAction::Copy)
    }

    pub fn volumes_to_copy(&self) -> impl Iterator<Item = &VolumePlan> {
        self.volumes
            .iter()
            .filter(|plan| !matches!(plan.action, VolumeAction::Skip { .. }))
    }

    /// An upper bound: image sizes count shared layers once per image.
    pub fn bytes_to_copy(&self) -> u64 {
        let images: u64 = self.images_to_copy().map(|plan| plan.image.size).sum();
        let volumes: u64 = self
            .volumes_to_copy()
            .filter_map(|plan| plan.volume.size)
            .sum();
        images + volumes
    }

    pub fn containers_to_recreate(&self) -> impl Iterator<Item = &ContainerPlan> {
        self.containers
            .iter()
            .filter(|plan| matches!(plan.action, ContainerAction::Recreate { .. }))
    }

    pub fn has_work(&self) -> bool {
        self.volumes_to_copy().next().is_some()
            || self.containers_to_recreate().next().is_some()
            || self
                .images
                .iter()
                .any(|plan| !matches!(plan.action, ImageAction::Skip { .. }))
    }
}

fn explicitly(scope: &Scope, matches: impl Fn(&str) -> bool) -> Option<bool> {
    match scope {
        Scope::All => Some(false),
        Scope::Nothing => None,
        Scope::Only(names) => names.iter().any(|name| matches(name)).then_some(true),
    }
}

fn image_action(
    image: &Image,
    source: &Inventory,
    target: &Inventory,
    state: &MigrationState,
    selection: &Selection,
) -> ImageAction {
    let skip = |reason| ImageAction::Skip { reason };
    let Some(explicit) = explicitly(&selection.images, |name| image.matches(name)) else {
        return skip(ImageSkip::NotSelected);
    };
    if !explicit && image.is_desktop_system() {
        return skip(ImageSkip::DesktopSystem);
    }
    if !explicit && !selection.include_dangling && image.is_dangling() {
        return skip(ImageSkip::Dangling);
    }
    let same_ids = !source.info.containerd_store && !target.info.containerd_store;
    let loaded_as = state
        .images
        .get(&image.id)
        .filter(|record| record.status == ItemStatus::Done)
        .and_then(|record| record.target_id.as_deref());
    let same_image = |other: &Image| {
        if same_ids {
            return other.id == image.id;
        }
        loaded_as == Some(other.id.as_str())
            || other
                .repo_digests
                .iter()
                .any(|d| image.repo_digests.contains(d))
    };
    let taken: Vec<String> = image
        .tags()
        .filter(|tag| {
            target
                .image_with_tag(tag)
                .is_some_and(|other| !same_image(other))
        })
        .map(str::to_owned)
        .collect();
    if !taken.is_empty() && !selection.overwrite {
        return skip(ImageSkip::TagTaken { tags: taken });
    }
    let present = if same_ids {
        target.image(&image.id)
    } else {
        target.images.iter().find(|other| same_image(other))
    };
    match present {
        Some(present) => {
            let missing: Vec<String> = image
                .tags()
                .filter(|tag| !present.tags().any(|t| t == *tag))
                .map(str::to_owned)
                .collect();
            match (missing.is_empty(), same_ids) {
                (true, _) => skip(ImageSkip::OnTarget),
                (false, true) => ImageAction::Tag { tags: missing },
                (false, false) => ImageAction::Copy,
            }
        }
        None => ImageAction::Copy,
    }
}

/// `containers` are the ones planned for recreation so far; their anonymous volumes count as
/// named by `--volume`, unless `--no-volumes` leaves every volume out.
fn volume_plans(
    source: &Inventory,
    target: &Inventory,
    state: &MigrationState,
    selection: &Selection,
    containers: &[ContainerPlan],
) -> Vec<VolumePlan> {
    let recreated: Vec<&Container> = containers
        .iter()
        .filter(|plan| matches!(plan.action, ContainerAction::Recreate { .. }))
        .map(|plan| &plan.container)
        .collect();
    let mut volumes: Vec<VolumePlan> = source
        .volumes
        .iter()
        .map(|volume| {
            let used_by: Vec<String> = recreated
                .iter()
                .filter(|c| c.volumes.contains(&volume.name))
                .map(|c| c.name.clone())
                .collect();
            let needed = !used_by.is_empty() && volume.is_anonymous();
            let running = source.running_users(&volume.name);
            let action = volume_action(volume, needed, &running, source, target, state, selection);
            let in_use_by = if matches!(action, VolumeAction::Skip { .. }) {
                Vec::new()
            } else {
                running
            };
            VolumePlan {
                volume: volume.clone(),
                action,
                in_use_by,
                used_by,
            }
        })
        .collect();
    volumes.sort_by(|a, b| a.volume.name.cmp(&b.volume.name));
    volumes
}

/// A volume the container mounts that will not be on the target after the run.
fn volume_not_copied(
    container: &Container,
    volumes: &[VolumePlan],
    target: &Inventory,
) -> Option<ContainerSkip> {
    container.volumes.iter().find_map(|name| {
        let plan = volumes.iter().find(|plan| plan.volume.name == *name)?;
        match &plan.action {
            VolumeAction::Skip { reason } if target.volume(name).is_none() => {
                Some(ContainerSkip::VolumeNotCopied {
                    volume: name.clone(),
                    reason: reason.clone(),
                })
            }
            _ => None,
        }
    })
}

/// `needed`: an anonymous volume a container to recreate keeps its data in.
fn volume_action(
    volume: &Volume,
    needed: bool,
    running: &[String],
    source: &Inventory,
    target: &Inventory,
    state: &MigrationState,
    selection: &Selection,
) -> VolumeAction {
    let skip = |reason| VolumeAction::Skip { reason };
    let explicit = match explicitly(&selection.volumes, |name| name == volume.name) {
        Some(explicit) => explicit || needed,
        None if needed && matches!(selection.volumes, Scope::Only(_)) => true,
        None => return skip(VolumeSkip::NotSelected),
    };
    if volume.driver != "local" {
        return skip(VolumeSkip::Driver {
            driver: volume.driver.clone(),
        });
    }
    if let Some(device) = volume.mount_device() {
        return skip(VolumeSkip::MountBacked {
            device: device.to_owned(),
        });
    }
    if !explicit && !selection.include_anonymous && volume.is_anonymous() {
        return skip(VolumeSkip::Anonymous);
    }
    let approved = match &selection.in_use {
        Scope::All => true,
        Scope::Nothing => false,
        Scope::Only(names) => names.contains(&volume.name),
    };
    if !running.is_empty() && !approved {
        return skip(VolumeSkip::InUse {
            containers: running.to_vec(),
        });
    }
    if source.images.is_empty() {
        return skip(VolumeSkip::NoSourceImage);
    }
    let Some(existing) = target.volume(&volume.name) else {
        return VolumeAction::Copy;
    };
    let owned = state.owns_volume(existing);
    let done = state
        .volumes
        .get(&volume.name)
        .is_some_and(|record| record.status == ItemStatus::Done);
    match (owned, done) {
        (true, false) => VolumeAction::Replace { resume: true },
        _ if selection.overwrite => VolumeAction::Replace { resume: false },
        (true, true) => skip(VolumeSkip::AlreadyMigrated),
        (false, _) => skip(VolumeSkip::ExistsOnTarget),
    }
}

fn container_action(
    container: &Container,
    target: &Inventory,
    state: &MigrationState,
    selection: &Selection,
) -> ContainerAction {
    let skip = |reason| ContainerAction::Skip { reason };
    let selected = match &selection.containers {
        Scope::All => true,
        Scope::Nothing => false,
        Scope::Only(names) => names.contains(&container.name) || names.contains(&container.id),
    };
    if !selected {
        return skip(ContainerSkip::NotSelected);
    }
    let earlier = state
        .containers
        .get(&container.id)
        .filter(|record| record.status == ItemStatus::Done)
        .and_then(|record| {
            target
                .containers
                .iter()
                .find(|c| Some(c.id.as_str()) == record.target_id.as_deref())
        });
    let replaces = match earlier {
        Some(copy) => {
            let missing: Vec<String> = container
                .volumes
                .iter()
                .filter(|volume| !copy.volumes.contains(volume))
                .cloned()
                .collect();
            if missing.is_empty() {
                return skip(ContainerSkip::Recreated {
                    name: copy.name.clone(),
                });
            }
            if !selection.overwrite || copy.running {
                return skip(ContainerSkip::RecreatedWithoutData {
                    name: copy.name.clone(),
                    volumes: missing,
                    running: copy.running,
                });
            }
            Some(copy)
        }
        None => None,
    };
    let warnings = match &container.recreation {
        Some(Recreation::Possible { warnings }) => warnings.clone(),
        Some(Recreation::Impossible { reason }) => return skip(reason.clone()),
        None => {
            return skip(ContainerSkip::Unreadable {
                error: "it was not inspected".to_owned(),
            });
        }
    };
    if let Some(copy) = replaces {
        return ContainerAction::Recreate {
            name: copy.name.clone(),
            warnings,
            replaces: Some(copy.id.clone()),
        };
    }
    let taken = |name: &str| target.containers.iter().any(|c| c.name == name);
    let renamed = format!("{}-dd", container.name);
    let name = match (taken(&container.name), taken(&renamed)) {
        (false, _) => container.name.clone(),
        (true, false) => renamed,
        (true, true) => {
            return skip(ContainerSkip::NameTaken {
                name: container.name.clone(),
            });
        }
    };
    ContainerAction::Recreate {
        name,
        warnings,
        replaces: None,
    }
}

fn compose_projects(containers: &[&Container]) -> Vec<ComposeProject> {
    let mut projects: Vec<ComposeProject> = Vec::new();
    for container in containers {
        let Some(name) = container.labels.get(COMPOSE_PROJECT) else {
            continue;
        };
        let index = match projects.iter().position(|p| &p.name == name) {
            Some(index) => index,
            None => {
                projects.push(ComposeProject {
                    name: name.clone(),
                    working_dir: container.labels.get(COMPOSE_WORKING_DIR).cloned(),
                    config_files: container.labels.get(COMPOSE_CONFIG_FILES).cloned(),
                    containers: Vec::new(),
                });
                projects.len() - 1
            }
        };
        projects[index].containers.push(container.name.clone());
    }
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    projects
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        inventory::tests::{image, volume},
        state::{ContainerRecord, VolumeRecord},
    };

    fn info(id: &str) -> EngineInfo {
        EngineInfo {
            id: id.to_owned(),
            name: "docker-desktop".to_owned(),
            operating_system: "Docker Desktop".to_owned(),
            os_type: "linux".to_owned(),
            server_version: "24.0.7".to_owned(),
            api_version: "1.43".to_owned(),
            arch: "amd64".to_owned(),
            containerd_store: false,
        }
    }

    fn inventory(id: &str, images: Vec<Image>, volumes: Vec<Volume>) -> Inventory {
        Inventory {
            info: info(id),
            images,
            volumes,
            containers: Vec::new(),
        }
    }

    fn container(name: &str, running: bool, volumes: &[&str], project: Option<&str>) -> Container {
        let mut labels = BTreeMap::new();
        if let Some(project) = project {
            labels.insert(COMPOSE_PROJECT.to_owned(), project.to_owned());
            labels.insert(COMPOSE_WORKING_DIR.to_owned(), r"C:\src\demo".to_owned());
            labels.insert(
                COMPOSE_CONFIG_FILES.to_owned(),
                r"C:\src\demo\compose.yaml".to_owned(),
            );
        }
        Container {
            id: format!("{name}-id"),
            name: name.to_owned(),
            image: "nginx:alpine".to_owned(),
            running,
            volumes: volumes.iter().map(|v| (*v).to_owned()).collect(),
            recreation: project.is_none().then(|| Recreation::Possible {
                warnings: Vec::new(),
            }),
            labels,
        }
    }

    fn actions(plan: &Plan) -> Vec<(String, ImageAction)> {
        plan.images
            .iter()
            .map(|p| (p.image.display_name(), p.action.clone()))
            .collect()
    }

    fn volume_actions(plan: &Plan) -> Vec<(String, VolumeAction)> {
        plan.volumes
            .iter()
            .map(|p| (p.volume.name.clone(), p.action.clone()))
            .collect()
    }

    fn skip_image(reason: ImageSkip) -> ImageAction {
        ImageAction::Skip { reason }
    }

    fn skip_volume(reason: VolumeSkip) -> VolumeAction {
        VolumeAction::Skip { reason }
    }

    #[test]
    fn images_are_copied_tagged_or_skipped() {
        let source = inventory(
            "DD",
            vec![
                image(
                    &"1".repeat(64),
                    &["alpine:3.21", "alpine:latest"],
                    8_000_000,
                ),
                image(&"2".repeat(64), &["busybox:latest"], 4_000_000),
                image(&"3".repeat(64), &["postgres:16"], 400_000_000),
                image(&"4".repeat(64), &["<none>:<none>"], 1_000),
                image(
                    &"5".repeat(64),
                    &["docker/desktop-vpnkit-controller:v2"],
                    1_000,
                ),
            ],
            Vec::new(),
        );
        let target = inventory(
            "WISP",
            vec![
                image(&"1".repeat(64), &["alpine:latest"], 8_000_000),
                image(&"2".repeat(64), &["busybox:latest"], 4_000_000),
            ],
            Vec::new(),
        );
        let state = MigrationState::new("DD", "WISP");
        let plan = Plan::compute(&source, &target, &state, &Selection::default()).unwrap();
        assert_eq!(
            actions(&plan),
            [
                ("444444444444".to_owned(), skip_image(ImageSkip::Dangling)),
                (
                    "alpine:3.21".to_owned(),
                    ImageAction::Tag {
                        tags: vec!["alpine:3.21".to_owned()],
                    },
                ),
                ("busybox:latest".to_owned(), skip_image(ImageSkip::OnTarget)),
                (
                    "docker/desktop-vpnkit-controller:v2".to_owned(),
                    skip_image(ImageSkip::DesktopSystem),
                ),
                ("postgres:16".to_owned(), ImageAction::Copy),
            ],
        );
        assert_eq!(plan.bytes_to_copy(), 400_000_000);
        assert!(plan.has_work());
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[test]
    fn an_explicit_selection_overrides_the_defaults() {
        let source = inventory(
            "DD",
            vec![
                image(&"1".repeat(64), &["alpine:latest"], 8),
                image(&"4".repeat(64), &[], 1),
            ],
            vec![volume("pgdata", 10), volume(&"a".repeat(64), 5)],
        );
        let target = inventory("WISP", Vec::new(), Vec::new());
        let selection = Selection {
            images: Scope::Only(BTreeSet::from(["444444444444".to_owned()])),
            volumes: Scope::Only(BTreeSet::from(["a".repeat(64)])),
            ..Selection::default()
        };
        let plan = Plan::compute(
            &source,
            &target,
            &MigrationState::new("DD", "WISP"),
            &selection,
        )
        .unwrap();
        assert_eq!(
            actions(&plan),
            [
                ("444444444444".to_owned(), ImageAction::Copy),
                (
                    "alpine:latest".to_owned(),
                    skip_image(ImageSkip::NotSelected)
                ),
            ],
        );
        assert_eq!(
            volume_actions(&plan),
            [
                ("a".repeat(64), VolumeAction::Copy),
                ("pgdata".to_owned(), skip_volume(VolumeSkip::NotSelected)),
            ],
        );
        let nothing = Selection {
            images: Scope::Nothing,
            volumes: Scope::Nothing,
            ..Selection::default()
        };
        let plan = Plan::compute(
            &source,
            &target,
            &MigrationState::new("DD", "WISP"),
            &nothing,
        )
        .unwrap();
        assert!(!plan.has_work());
    }

    #[test]
    fn volumes_follow_the_skip_and_resume_rules() {
        let mut nfs = volume("nfs", 0);
        nfs.options.insert("type".to_owned(), "nfs".to_owned());
        nfs.options
            .insert("device".to_owned(), ":/export".to_owned());
        let mut plugin = volume("cloud", 0);
        plugin.driver = "rexray".to_owned();
        let mut source = inventory(
            "DD",
            vec![image(&"1".repeat(64), &["alpine:latest"], 8)],
            vec![
                volume("fresh", 100),
                volume("busy", 50),
                volume("mine", 10),
                volume("partial", 20),
                volume("done", 30),
                volume(&"b".repeat(64), 5),
                nfs,
                plugin,
            ],
        );
        source.containers = vec![
            container("db", true, &["busy"], None),
            container("old", false, &["fresh"], None),
        ];
        let mut recreated = volume("recreated", 1);
        recreated.created_at = Some("2026-12-05T09:00:00Z".to_owned());
        source.volumes.push(volume("recreated", 1));
        let target = inventory(
            "WISP",
            Vec::new(),
            vec![
                volume("mine", 1),
                volume("partial", 1),
                volume("done", 30),
                recreated,
            ],
        );
        let mut state = MigrationState::new("DD", "WISP");
        for (name, status) in [
            ("partial", ItemStatus::InProgress),
            ("done", ItemStatus::Done),
            ("recreated", ItemStatus::InProgress),
        ] {
            state.volumes.insert(
                name.to_owned(),
                VolumeRecord {
                    status,
                    created_by_migration: true,
                    target_created_at: volume(name, 1).created_at,
                    bytes: 0,
                    manifest: None,
                    error: None,
                },
            );
        }
        let plan = Plan::compute(&source, &target, &state, &Selection::default()).unwrap();
        assert_eq!(
            volume_actions(&plan),
            [
                ("b".repeat(64), skip_volume(VolumeSkip::Anonymous)),
                (
                    "busy".to_owned(),
                    skip_volume(VolumeSkip::InUse {
                        containers: vec!["db".to_owned()],
                    }),
                ),
                (
                    "cloud".to_owned(),
                    skip_volume(VolumeSkip::Driver {
                        driver: "rexray".to_owned(),
                    }),
                ),
                ("done".to_owned(), skip_volume(VolumeSkip::AlreadyMigrated)),
                ("fresh".to_owned(), VolumeAction::Copy),
                ("mine".to_owned(), skip_volume(VolumeSkip::ExistsOnTarget)),
                (
                    "nfs".to_owned(),
                    skip_volume(VolumeSkip::MountBacked {
                        device: ":/export".to_owned(),
                    }),
                ),
                ("partial".to_owned(), VolumeAction::Replace { resume: true }),
                (
                    "recreated".to_owned(),
                    skip_volume(VolumeSkip::ExistsOnTarget),
                ),
            ],
        );
        assert_eq!(plan.bytes_to_copy(), 120 + 8);

        let eager = Selection {
            in_use: Scope::All,
            overwrite: true,
            ..Selection::default()
        };
        let plan = Plan::compute(&source, &target, &state, &eager).unwrap();
        let by_name = |name: &str| {
            plan.volumes
                .iter()
                .find(|p| p.volume.name == name)
                .unwrap()
                .clone()
        };
        assert_eq!(by_name("busy").action, VolumeAction::Copy);
        assert_eq!(by_name("busy").in_use_by, ["db"]);
        assert_eq!(
            by_name("mine").action,
            VolumeAction::Replace { resume: false },
        );
        assert_eq!(
            by_name("done").action,
            VolumeAction::Replace { resume: false },
        );
        assert!(plan.warnings.contains(&PlanWarning::VolumeInUse {
            volume: "busy".to_owned(),
            containers: vec!["db".to_owned()],
        }));
    }

    #[test]
    fn containers_are_listed_by_project() {
        let mut source = inventory("DD", Vec::new(), Vec::new());
        source.containers = vec![
            container("web", true, &[], None),
            container("demo-db-1", false, &[], Some("demo")),
            container("demo-app-1", true, &[], Some("demo")),
            container("k8s_POD_x", true, &[], None),
        ];
        let target = inventory("WISP", Vec::new(), Vec::new());
        let plan = Plan::compute(
            &source,
            &target,
            &MigrationState::new("DD", "WISP"),
            &Selection::default(),
        )
        .unwrap();
        assert_eq!(
            plan.containers
                .iter()
                .map(|c| (c.container.name.as_str(), c.action.clone()))
                .collect::<Vec<_>>(),
            [(
                "web",
                ContainerAction::Skip {
                    reason: ContainerSkip::NotSelected,
                },
            )],
        );
        assert!(!plan.has_work());
        assert_eq!(plan.compose_projects.len(), 1);
        let demo = &plan.compose_projects[0];
        assert_eq!(demo.containers, ["demo-db-1", "demo-app-1"]);
        assert_eq!(
            demo.up_command(),
            r#"docker compose -p demo -f "C:\src\demo\compose.yaml" up -d"#,
        );
    }

    #[test]
    fn only_selected_containers_are_recreated_under_a_free_name() {
        let mut source = inventory("DD", Vec::new(), Vec::new());
        let mut bound = container("bound", false, &[], None);
        bound.recreation = Some(Recreation::Impossible {
            reason: ContainerSkip::AutoRemove,
        });
        source.containers = vec![
            container("web", true, &[], None),
            container("api", false, &[], None),
            container("old", false, &[], None),
            container("cron", false, &[], None),
            bound,
        ];
        let mut target = inventory("WISP", Vec::new(), Vec::new());
        let mut copy = container("old", false, &[], None);
        copy.id = "new-id".to_owned();
        target.containers = vec![
            container("api", false, &[], None),
            container("cron", false, &[], None),
            container("cron-dd", false, &[], None),
            copy,
        ];
        let mut state = MigrationState::new("DD", "WISP");
        state.containers.insert(
            "old-id".to_owned(),
            ContainerRecord {
                status: ItemStatus::Done,
                name: "old".to_owned(),
                target_id: Some("new-id".to_owned()),
                error: None,
            },
        );
        let all = Selection {
            containers: Scope::All,
            ..Selection::default()
        };
        let plan = Plan::compute(&source, &target, &state, &all).unwrap();
        let actions: Vec<(&str, ContainerAction)> = plan
            .containers
            .iter()
            .map(|c| (c.container.name.as_str(), c.action.clone()))
            .collect();
        let recreate = |name: &str| ContainerAction::Recreate {
            name: name.to_owned(),
            warnings: Vec::new(),
            replaces: None,
        };
        let skip = |reason| ContainerAction::Skip { reason };
        assert_eq!(
            actions,
            [
                ("web", recreate("web")),
                ("api", recreate("api-dd")),
                (
                    "old",
                    skip(ContainerSkip::Recreated {
                        name: "old".to_owned(),
                    }),
                ),
                (
                    "cron",
                    skip(ContainerSkip::NameTaken {
                        name: "cron".to_owned(),
                    }),
                ),
                ("bound", skip(ContainerSkip::AutoRemove)),
            ],
        );
        assert!(plan.has_work());

        let only_web = Selection {
            containers: Scope::Only(BTreeSet::from(["web".to_owned()])),
            ..Selection::default()
        };
        let plan = Plan::compute(&source, &target, &state, &only_web).unwrap();
        assert_eq!(plan.containers_to_recreate().count(), 1);

        target.containers.retain(|c| c.id != "new-id");
        let plan = Plan::compute(&source, &target, &state, &all).unwrap();
        assert_eq!(
            plan.containers[2].action,
            recreate("old"),
            "a copy removed from Wisp is created again",
        );
    }

    fn by_name<'a>(plan: &'a Plan, name: &str) -> &'a VolumePlan {
        plan.volumes.iter().find(|p| p.volume.name == name).unwrap()
    }

    fn container_action_of<'a>(plan: &'a Plan, name: &str) -> &'a ContainerAction {
        &plan
            .containers
            .iter()
            .find(|c| c.container.name == name)
            .unwrap()
            .action
    }

    #[test]
    fn anonymous_volumes_follow_the_containers_that_keep_data_in_them() {
        let (own, shared, leftover, busy) = (
            "a".repeat(64),
            "b".repeat(64),
            "c".repeat(64),
            "d".repeat(64),
        );
        let mut source = inventory(
            "DD",
            vec![image(&"1".repeat(64), &["postgres:18"], 8)],
            vec![
                volume(&own, 10),
                volume(&shared, 20),
                volume(&leftover, 30),
                volume(&busy, 40),
                volume("pgdata", 50),
            ],
        );
        source.containers = vec![
            container("db", false, &[&own, &shared], None),
            container("worker", false, &[&shared], None),
            container("live", true, &[&busy], None),
            container("idle", false, &[&leftover], None),
        ];
        let target = inventory("WISP", Vec::new(), Vec::new());
        let state = MigrationState::new("DD", "WISP");
        let picked = |volumes: Scope| Selection {
            volumes,
            containers: Scope::Only(BTreeSet::from([
                "db".to_owned(),
                "worker".to_owned(),
                "live".to_owned(),
            ])),
            ..Selection::default()
        };
        let recreate = |name: &str| ContainerAction::Recreate {
            name: name.to_owned(),
            warnings: Vec::new(),
            replaces: None,
        };

        let plan = Plan::compute(&source, &target, &state, &picked(Scope::All)).unwrap();
        assert_eq!(by_name(&plan, &own).action, VolumeAction::Copy);
        assert_eq!(by_name(&plan, &own).used_by, ["db"]);
        assert_eq!(by_name(&plan, &shared).action, VolumeAction::Copy);
        assert_eq!(by_name(&plan, &shared).used_by, ["db", "worker"]);
        assert_eq!(
            by_name(&plan, &leftover).action,
            skip_volume(VolumeSkip::Anonymous),
        );
        assert_eq!(by_name(&plan, "pgdata").action, VolumeAction::Copy);
        assert!(by_name(&plan, "pgdata").used_by.is_empty());
        assert_eq!(container_action_of(&plan, "db"), &recreate("db"));
        assert_eq!(container_action_of(&plan, "worker"), &recreate("worker"));
        let live = ContainerSkip::VolumeNotCopied {
            volume: busy.clone(),
            reason: VolumeSkip::InUse {
                containers: vec!["live".to_owned()],
            },
        };
        assert_eq!(
            container_action_of(&plan, "live"),
            &ContainerAction::Skip {
                reason: live.clone(),
            },
        );
        assert!(live.to_string().contains("--include-in-use"), "{live}");
        assert_eq!(
            by_name(&plan, &busy).action,
            skip_volume(VolumeSkip::Anonymous),
            "a skipped container pulls nothing in",
        );

        let in_use = Selection {
            in_use: Scope::All,
            ..picked(Scope::All)
        };
        let plan = Plan::compute(&source, &target, &state, &in_use).unwrap();
        assert_eq!(container_action_of(&plan, "live"), &recreate("live"));
        assert_eq!(by_name(&plan, &busy).in_use_by, ["live"]);

        let other_approved = Selection {
            in_use: Scope::Only(BTreeSet::from(["pgdata".to_owned()])),
            ..picked(Scope::All)
        };
        let plan = Plan::compute(&source, &target, &state, &other_approved).unwrap();
        assert_eq!(
            container_action_of(&plan, "live"),
            &ContainerAction::Skip {
                reason: live.clone(),
            },
            "GH-186: the container does not approve its volume in use",
        );
        let approved = Selection {
            in_use: Scope::Only(BTreeSet::from([busy.clone()])),
            ..picked(Scope::All)
        };
        let plan = Plan::compute(&source, &target, &state, &approved).unwrap();
        assert_eq!(container_action_of(&plan, "live"), &recreate("live"));
        assert_eq!(by_name(&plan, &busy).action, VolumeAction::Copy);

        let only_pgdata = picked(Scope::Only(BTreeSet::from(["pgdata".to_owned()])));
        let plan = Plan::compute(&source, &target, &state, &only_pgdata).unwrap();
        assert_eq!(by_name(&plan, &own).action, VolumeAction::Copy);
        assert_eq!(by_name(&plan, &shared).action, VolumeAction::Copy);
        assert_eq!(
            by_name(&plan, &leftover).action,
            skip_volume(VolumeSkip::NotSelected),
        );

        let plan = Plan::compute(&source, &target, &state, &picked(Scope::Nothing)).unwrap();
        assert!(plan.volumes_to_copy().next().is_none());
        let left_out = ContainerSkip::VolumeNotCopied {
            volume: own.clone(),
            reason: VolumeSkip::NotSelected,
        };
        assert_eq!(
            container_action_of(&plan, "db"),
            &ContainerAction::Skip {
                reason: left_out.clone(),
            },
        );
        assert!(left_out.to_string().contains("--no-volumes"), "{left_out}");
        assert!(matches!(
            container_action_of(&plan, "worker"),
            ContainerAction::Skip {
                reason: ContainerSkip::VolumeNotCopied { .. },
            },
        ));

        let mut on_wisp = inventory("WISP", Vec::new(), vec![volume(&own, 10)]);
        on_wisp.info = target.info.clone();
        let plan = Plan::compute(&source, &on_wisp, &state, &picked(Scope::All)).unwrap();
        assert_eq!(
            by_name(&plan, &own).action,
            skip_volume(VolumeSkip::ExistsOnTarget),
        );
        assert_eq!(by_name(&plan, &own).used_by, ["db"]);
        assert_eq!(
            container_action_of(&plan, "db"),
            &recreate("db"),
            "a volume already on Wisp is mounted as it is",
        );
        let overwrite = Selection {
            overwrite: true,
            ..picked(Scope::All)
        };
        let plan = Plan::compute(&source, &on_wisp, &state, &overwrite).unwrap();
        assert_eq!(
            by_name(&plan, &own).action,
            VolumeAction::Replace { resume: false },
        );
    }

    #[test]
    fn a_named_volume_left_out_skips_the_container() {
        let mut source = inventory(
            "DD",
            vec![image(&"1".repeat(64), &["postgres:18"], 8)],
            vec![volume("pgdata", 10), volume("other", 10)],
        );
        source.containers = vec![container("db", false, &["pgdata"], None)];
        let selection = Selection {
            volumes: Scope::Only(BTreeSet::from(["other".to_owned()])),
            containers: Scope::All,
            ..Selection::default()
        };
        let state = MigrationState::new("DD", "WISP");
        let target = inventory("WISP", Vec::new(), Vec::new());
        let plan = Plan::compute(&source, &target, &state, &selection).unwrap();
        assert_eq!(
            container_action_of(&plan, "db"),
            &ContainerAction::Skip {
                reason: ContainerSkip::VolumeNotCopied {
                    volume: "pgdata".to_owned(),
                    reason: VolumeSkip::NotSelected,
                },
            },
        );
        let target = inventory("WISP", Vec::new(), vec![volume("pgdata", 1)]);
        let plan = Plan::compute(&source, &target, &state, &selection).unwrap();
        assert!(matches!(
            container_action_of(&plan, "db"),
            ContainerAction::Recreate { .. },
        ));
    }

    #[test]
    fn a_copy_recreated_without_its_data_is_replaced_only_with_overwrite() {
        let (data, empty) = ("a".repeat(64), "e".repeat(64));
        let mut source = inventory(
            "DD",
            vec![image(&"1".repeat(64), &["postgres:18"], 8)],
            vec![volume(&data, 10)],
        );
        source.containers = vec![container("pg", false, &[&data], None)];
        let mut copy = container("pg", false, &[&empty], None);
        copy.id = "copy-id".to_owned();
        let mut target = inventory("WISP", Vec::new(), vec![volume(&empty, 1)]);
        target.containers = vec![copy];
        let mut state = MigrationState::new("DD", "WISP");
        state.containers.insert(
            "pg-id".to_owned(),
            ContainerRecord {
                status: ItemStatus::Done,
                name: "pg".to_owned(),
                target_id: Some("copy-id".to_owned()),
                error: None,
            },
        );
        let only_pg = Selection {
            containers: Scope::Only(BTreeSet::from(["pg".to_owned()])),
            ..Selection::default()
        };
        let without_data = |running| ContainerAction::Skip {
            reason: ContainerSkip::RecreatedWithoutData {
                name: "pg".to_owned(),
                volumes: vec![data.clone()],
                running,
            },
        };

        let plan = Plan::compute(&source, &target, &state, &only_pg).unwrap();
        assert_eq!(container_action_of(&plan, "pg"), &without_data(false));
        assert_eq!(
            by_name(&plan, &data).action,
            skip_volume(VolumeSkip::Anonymous),
        );
        let ContainerAction::Skip { reason } = container_action_of(&plan, "pg") else {
            unreachable!();
        };
        let guidance = reason.to_string();
        assert!(
            guidance.contains("--overwrite") && guidance.contains("docker rm pg"),
            "{guidance}",
        );

        let overwrite = Selection {
            overwrite: true,
            ..only_pg.clone()
        };
        let plan = Plan::compute(&source, &target, &state, &overwrite).unwrap();
        assert_eq!(
            container_action_of(&plan, "pg"),
            &ContainerAction::Recreate {
                name: "pg".to_owned(),
                warnings: Vec::new(),
                replaces: Some("copy-id".to_owned()),
            },
        );
        assert_eq!(by_name(&plan, &data).action, VolumeAction::Copy);
        assert_eq!(by_name(&plan, &data).used_by, ["pg"]);

        target.containers[0].running = true;
        let plan = Plan::compute(&source, &target, &state, &overwrite).unwrap();
        assert_eq!(container_action_of(&plan, "pg"), &without_data(true));

        target.containers[0].running = false;
        target.containers[0].volumes = vec![data.clone()];
        let plan = Plan::compute(&source, &target, &state, &overwrite).unwrap();
        assert_eq!(
            container_action_of(&plan, "pg"),
            &ContainerAction::Skip {
                reason: ContainerSkip::Recreated {
                    name: "pg".to_owned(),
                },
            },
            "a copy with its data is left alone",
        );
    }

    #[test]
    fn desktop_os_variants_control_the_foreign_engine_warning() {
        let mut source = inventory("DD", Vec::new(), Vec::new());
        let target = inventory("WISP", Vec::new(), Vec::new());
        let state = MigrationState::new("DD", "WISP");
        for (os, desktop) in [
            ("Docker Desktop", true),
            ("Docker Desktop (containerized)", true),
            ("Docker Desktop (WSL 2)", true),
            ("Alpine Linux v3.22", false),
            ("Docker Desktop Clone", false),
            ("Docker Desktop ()", false),
            ("Docker Desktop (containerized) Clone", false),
            ("Docker Desktop (unfinished", false),
        ] {
            source.info.operating_system = os.to_owned();
            assert_eq!(source.info.is_docker_desktop(), desktop, "{os}");
            let plan = Plan::compute(&source, &target, &state, &Selection::default()).unwrap();
            let foreign = plan.warnings.iter().any(|warning| {
                matches!(warning, PlanWarning::NotDockerDesktop { operating_system } if operating_system == os)
            });
            assert_eq!(foreign, !desktop, "{os}");
        }
    }

    #[test]
    fn the_same_engine_and_windows_engines_are_refused() {
        let source = inventory("SAME", Vec::new(), Vec::new());
        let state = MigrationState::new("SAME", "SAME");
        assert!(matches!(
            Plan::compute(&source, &source, &state, &Selection::default()),
            Err(MigrateError::SameEngine { .. }),
        ));
        let mut windows = inventory("DD", Vec::new(), Vec::new());
        windows.info.os_type = "windows".to_owned();
        let target = inventory("WISP", Vec::new(), Vec::new());
        assert!(matches!(
            Plan::compute(&windows, &target, &state, &Selection::default()),
            Err(MigrateError::NotLinux { .. }),
        ));
    }

    #[test]
    fn a_containerd_source_matches_by_tag_and_digest() {
        let mut source = inventory(
            "DD",
            vec![
                image(&"9".repeat(64), &["alpine:latest"], 8),
                image(&"8".repeat(64), &["app:1"], 8),
            ],
            Vec::new(),
        );
        source.info.containerd_store = true;
        source.images[0].repo_digests = vec!["alpine@sha256:abc".to_owned()];
        source.images[1].repo_digests = vec!["app@sha256:def".to_owned()];
        let mut present = image(&"7".repeat(64), &["alpine:latest", "app:1"], 8);
        present.repo_digests = vec!["alpine@sha256:abc".to_owned()];
        let target = inventory("WISP", vec![present], Vec::new());
        let plan = Plan::compute(
            &source,
            &target,
            &MigrationState::new("DD", "WISP"),
            &Selection::default(),
        )
        .unwrap();
        assert_eq!(
            actions(&plan),
            [
                ("alpine:latest".to_owned(), skip_image(ImageSkip::OnTarget)),
                (
                    "app:1".to_owned(),
                    skip_image(ImageSkip::TagTaken {
                        tags: vec!["app:1".to_owned()],
                    }),
                ),
            ],
        );
        assert!(plan.warnings.contains(&PlanWarning::ContainerdStore));
    }
    #[test]
    fn a_tag_on_another_target_image_needs_overwrite() {
        let source = inventory(
            "DD",
            vec![
                image(&"1".repeat(64), &["app:1", "app:latest"], 8),
                image(&"2".repeat(64), &["tool:1", "tool:2"], 8),
            ],
            Vec::new(),
        );
        let target = inventory(
            "WISP",
            vec![
                image(&"9".repeat(64), &["app:latest"], 8),
                image(&"2".repeat(64), &["tool:1"], 8),
                image(&"8".repeat(64), &["tool:2"], 8),
            ],
            Vec::new(),
        );
        let state = MigrationState::new("DD", "WISP");
        let plan = Plan::compute(&source, &target, &state, &Selection::default()).unwrap();
        assert_eq!(
            actions(&plan),
            [
                (
                    "app:1".to_owned(),
                    skip_image(ImageSkip::TagTaken {
                        tags: vec!["app:latest".to_owned()],
                    }),
                ),
                (
                    "tool:1".to_owned(),
                    skip_image(ImageSkip::TagTaken {
                        tags: vec!["tool:2".to_owned()],
                    }),
                ),
            ],
        );
        assert!(!plan.has_work());
        let overwrite = Selection {
            overwrite: true,
            ..Selection::default()
        };
        let plan = Plan::compute(&source, &target, &state, &overwrite).unwrap();
        assert_eq!(
            actions(&plan),
            [
                ("app:1".to_owned(), ImageAction::Copy),
                (
                    "tool:1".to_owned(),
                    ImageAction::Tag {
                        tags: vec!["tool:2".to_owned()],
                    },
                ),
            ],
        );
        assert!(plan.overwrite);
    }

    #[test]
    fn a_source_without_images_skips_its_volumes() {
        let source = inventory("DD", Vec::new(), vec![volume("pgdata", 10)]);
        let target = inventory("WISP", Vec::new(), Vec::new());
        let plan = Plan::compute(
            &source,
            &target,
            &MigrationState::new("DD", "WISP"),
            &Selection::default(),
        )
        .unwrap();
        assert_eq!(
            volume_actions(&plan),
            [("pgdata".to_owned(), skip_volume(VolumeSkip::NoSourceImage))],
        );
        assert!(!plan.has_work());
        assert!(
            VolumeSkip::NoSourceImage
                .to_string()
                .contains("docker pull"),
        );
    }

    #[test]
    fn a_containerd_image_loaded_before_is_recognized_by_its_recorded_target_id() {
        let mut source = inventory(
            "DD",
            vec![image(&"9".repeat(64), &["built:1"], 8)],
            Vec::new(),
        );
        source.info.containerd_store = true;
        let target = inventory(
            "WISP",
            vec![image(&"7".repeat(64), &["built:1"], 8)],
            Vec::new(),
        );
        let mut state = MigrationState::new("DD", "WISP");
        let plan = Plan::compute(&source, &target, &state, &Selection::default()).unwrap();
        assert!(matches!(
            plan.images[0].action,
            ImageAction::Skip {
                reason: ImageSkip::TagTaken { .. },
            },
        ));
        state.images.insert(
            format!("sha256:{}", "9".repeat(64)),
            crate::state::ImageRecord {
                status: ItemStatus::Done,
                refs: vec!["built:1".to_owned()],
                bytes: 8,
                target_id: Some(format!("sha256:{}", "7".repeat(64))),
                error: None,
            },
        );
        let plan = Plan::compute(&source, &target, &state, &Selection::default()).unwrap();
        assert_eq!(plan.images[0].action, skip_image(ImageSkip::OnTarget));
    }
}
