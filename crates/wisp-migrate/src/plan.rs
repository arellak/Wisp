//! What a run will do with every image and volume, computed from both inventories and the
//! state of earlier runs. Pure, so `--dry-run` shows exactly what the run then does.

use std::{collections::BTreeSet, fmt};

use serde::Serialize;

use crate::{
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

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selection {
    pub images: Scope,
    pub volumes: Scope,
    pub include_dangling: bool,
    pub include_anonymous: bool,
    /// Copy volumes that running source containers use; the copy may be inconsistent.
    pub include_in_use: bool,
    /// Replace volumes that already exist on the target.
    pub overwrite: bool,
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
#[serde(rename_all = "snake_case")]
pub enum ImageSkip {
    NotSelected,
    Dangling,
    DesktopSystem,
    OnTarget,
}

impl fmt::Display for ImageSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotSelected => "not selected",
            Self::Dangling => "dangling (untagged); pass --include-dangling to copy it",
            Self::DesktopSystem => "belongs to Docker Desktop itself",
            Self::OnTarget => "already on Wisp",
        })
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
    Driver { driver: String },
    MountBacked { device: String },
    InUse { containers: Vec<String> },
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
pub struct Plan {
    pub source: EngineInfo,
    pub target: EngineInfo,
    pub images: Vec<ImagePlan>,
    pub volumes: Vec<VolumePlan>,
    /// Standalone containers; they are not migrated.
    pub containers: Vec<Container>,
    pub compose_projects: Vec<ComposeProject>,
    pub warnings: Vec<PlanWarning>,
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
        }
        let mut images: Vec<ImagePlan> = source
            .images
            .iter()
            .map(|image| ImagePlan {
                image: image.clone(),
                action: image_action(image, source, target, selection),
            })
            .collect();
        images.sort_by_key(|plan| plan.image.display_name());
        let mut volumes: Vec<VolumePlan> = source
            .volumes
            .iter()
            .map(|volume| {
                let running = source.running_users(&volume.name);
                let action = volume_action(volume, &running, target, state, selection);
                let in_use_by = if matches!(action, VolumeAction::Skip { .. }) {
                    Vec::new()
                } else {
                    running
                };
                VolumePlan {
                    volume: volume.clone(),
                    action,
                    in_use_by,
                }
            })
            .collect();
        volumes.sort_by(|a, b| a.volume.name.cmp(&b.volume.name));
        warnings.extend(
            volumes
                .iter()
                .filter(|plan| !plan.in_use_by.is_empty())
                .map(|plan| PlanWarning::VolumeInUse {
                    volume: plan.volume.name.clone(),
                    containers: plan.in_use_by.clone(),
                }),
        );
        let user_containers = source.containers.iter().filter(|c| !c.is_desktop_system());
        let (composed, standalone): (Vec<&Container>, Vec<&Container>) =
            user_containers.partition(|c| c.compose_project().is_some());
        Ok(Self {
            source: source.info.clone(),
            target: target.info.clone(),
            images,
            volumes,
            containers: standalone.into_iter().cloned().collect(),
            compose_projects: compose_projects(&composed),
            warnings,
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

    pub fn has_work(&self) -> bool {
        self.volumes_to_copy().next().is_some()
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
    if same_ids && let Some(present) = target.image(&image.id) {
        let missing: Vec<String> = image
            .tags()
            .filter(|tag| !present.tags().any(|t| t == *tag))
            .map(str::to_owned)
            .collect();
        return if missing.is_empty() {
            skip(ImageSkip::OnTarget)
        } else {
            ImageAction::Tag { tags: missing }
        };
    }
    if !same_ids && !image.is_dangling() {
        let tags_present = image.tags().all(|tag| target.has_tag(tag));
        let digests_shared = target.images.iter().any(|other| {
            other
                .repo_digests
                .iter()
                .any(|d| image.repo_digests.contains(d))
        });
        if tags_present && digests_shared {
            return skip(ImageSkip::OnTarget);
        }
    }
    ImageAction::Copy
}

fn volume_action(
    volume: &Volume,
    running: &[String],
    target: &Inventory,
    state: &MigrationState,
    selection: &Selection,
) -> VolumeAction {
    let skip = |reason| VolumeAction::Skip { reason };
    let Some(explicit) = explicitly(&selection.volumes, |name| name == volume.name) else {
        return skip(VolumeSkip::NotSelected);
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
    if !running.is_empty() && !selection.include_in_use {
        return skip(VolumeSkip::InUse {
            containers: running.to_vec(),
        });
    }
    if target.volume(&volume.name).is_none() {
        return VolumeAction::Copy;
    }
    match state.volumes.get(&volume.name) {
        Some(record) if record.created_by_migration && record.status != ItemStatus::Done => {
            VolumeAction::Replace { resume: true }
        }
        _ if selection.overwrite => VolumeAction::Replace { resume: false },
        Some(record) if record.created_by_migration => skip(VolumeSkip::AlreadyMigrated),
        _ => skip(VolumeSkip::ExistsOnTarget),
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
        state::VolumeRecord,
    };

    fn info(id: &str) -> EngineInfo {
        EngineInfo {
            id: id.to_owned(),
            name: "docker-desktop".to_owned(),
            operating_system: "Docker Desktop".to_owned(),
            os_type: "linux".to_owned(),
            server_version: "24.0.7".to_owned(),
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
        let state = MigrationState::new("DD");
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
        let plan = Plan::compute(&source, &target, &MigrationState::new("DD"), &selection).unwrap();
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
        let plan = Plan::compute(&source, &target, &MigrationState::new("DD"), &nothing).unwrap();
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
            Vec::new(),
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
        let target = inventory(
            "WISP",
            Vec::new(),
            vec![volume("mine", 1), volume("partial", 1), volume("done", 30)],
        );
        let mut state = MigrationState::new("DD");
        for (name, status) in [
            ("partial", ItemStatus::InProgress),
            ("done", ItemStatus::Done),
        ] {
            state.volumes.insert(
                name.to_owned(),
                VolumeRecord {
                    status,
                    created_by_migration: true,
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
            ],
        );
        assert_eq!(plan.bytes_to_copy(), 120);

        let eager = Selection {
            include_in_use: true,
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
            VolumeAction::Replace { resume: false }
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
            &MigrationState::new("DD"),
            &Selection::default(),
        )
        .unwrap();
        assert_eq!(
            plan.containers
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["web"],
        );
        assert_eq!(plan.compose_projects.len(), 1);
        let demo = &plan.compose_projects[0];
        assert_eq!(demo.containers, ["demo-db-1", "demo-app-1"]);
        assert_eq!(
            demo.up_command(),
            r#"docker compose -p demo -f "C:\src\demo\compose.yaml" up -d"#,
        );
    }

    #[test]
    fn the_same_engine_and_windows_engines_are_refused() {
        let source = inventory("SAME", Vec::new(), Vec::new());
        let state = MigrationState::new("SAME");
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
            &MigrationState::new("DD"),
            &Selection::default(),
        )
        .unwrap();
        assert_eq!(
            actions(&plan),
            [
                ("alpine:latest".to_owned(), skip_image(ImageSkip::OnTarget)),
                ("app:1".to_owned(), ImageAction::Copy),
            ],
        );
        assert!(plan.warnings.contains(&PlanWarning::ContainerdStore));
    }
}
