//! The wizard's state between the service's updates and the user's clicks: which items are
//! picked, what the space check says, and how far the run is.

use wisp_migrate::{
    Plan, Space,
    containers::ContainerSkip,
    plan::{ContainerAction, ImageAction, ImageSkip, VolumeAction, VolumeSkip},
    run::{ItemKind, Outcome},
    settings::SettingsPlan,
};

use crate::{
    services::migration::{Choices, ItemProgress, Review, WorkItem},
    state::{migration::text, resources::format},
    ui::{self, StatusTone},
};

#[derive(Debug, Clone, PartialEq)]
pub struct ReviewItem {
    /// The image ID, or the volume or container name, as the selection names it.
    pub key: String,
    pub name: String,
    /// What a copy writes; `None` when the engine did not say.
    pub bytes: Option<u64>,
    pub detail: String,
    pub reason: String,
    pub tone: StatusTone,
    pub selectable: bool,
    pub selected: bool,
    /// The containers, by key, whose ticking copies this unticked volume as well.
    pub follows: Vec<String>,
}

impl ReviewItem {
    pub fn row(&self) -> ui::MigrationItem {
        ui::MigrationItem {
            name: self.name.as_str().into(),
            detail: self.detail.as_str().into(),
            reason: self.reason.as_str().into(),
            selectable: self.selectable,
            selected: self.selected,
            tone: self.tone,
        }
    }
}

fn size(bytes: u64) -> String {
    format::size(i64::try_from(bytes).unwrap_or(i64::MAX))
}

pub fn image_items(plan: &Plan) -> Vec<ReviewItem> {
    plan.images
        .iter()
        .map(|item| {
            let image = &item.image;
            let mut row = ReviewItem {
                key: image.id.clone(),
                name: image.display_name(),
                bytes: Some(image.size),
                detail: size(image.size),
                reason: String::new(),
                tone: StatusTone::Neutral,
                selectable: true,
                selected: true,
                follows: Vec::new(),
            };
            match &item.action {
                ImageAction::Copy => {}
                ImageAction::Tag { tags } => {
                    row.bytes = Some(0);
                    row.detail = "On Wisp".to_owned();
                    row.reason = format!("Only the tags {} are added.", tags.join(", "));
                    row.tone = StatusTone::Info;
                }
                ImageAction::Skip { reason } => {
                    row.selected = false;
                    row.selectable = matches!(reason, ImageSkip::NotSelected | ImageSkip::Dangling);
                    row.reason = text::image_skip(reason);
                    row.tone = text::image_skip_tone(reason);
                }
            }
            row
        })
        .collect()
}

pub fn volume_items(plan: &Plan) -> Vec<ReviewItem> {
    plan.volumes
        .iter()
        .map(|item| {
            let volume = &item.volume;
            let mut row = ReviewItem {
                key: volume.name.clone(),
                name: volume.name.clone(),
                bytes: volume.size,
                detail: volume.size.map_or_else(|| "Size unknown".to_owned(), size),
                reason: String::new(),
                tone: StatusTone::Neutral,
                selectable: true,
                selected: true,
                follows: Vec::new(),
            };
            match &item.action {
                VolumeAction::Copy if volume.is_anonymous() && !item.used_by.is_empty() => {
                    row.selected = false;
                    row.reason = text::volume_used_by(&item.used_by);
                    row.follows.clone_from(&item.used_by);
                }
                VolumeAction::Copy => {}
                VolumeAction::Replace { resume: true } => {
                    row.reason =
                        "An earlier run left it unfinished; it is copied again.".to_owned();
                    row.tone = StatusTone::Info;
                }
                VolumeAction::Replace { resume: false } => {
                    row.reason = "Replaces the volume of this name on Wisp.".to_owned();
                    row.tone = StatusTone::Warning;
                }
                VolumeAction::Skip { reason } => {
                    row.selected = false;
                    row.selectable = matches!(
                        reason,
                        VolumeSkip::NotSelected | VolumeSkip::Anonymous | VolumeSkip::InUse { .. },
                    );
                    row.reason = text::volume_skip(reason);
                    row.tone = text::volume_skip_tone(reason);
                }
            }
            row
        })
        .collect()
}

/// Never ticked up front: recreating containers is opt-in. The review plan asks for all of
/// them, so a skip here is a real obstacle, except a volume in use: the run copies the volumes
/// the user ticks even then.
pub fn container_items(plan: &Plan) -> Vec<ReviewItem> {
    plan.containers
        .iter()
        .map(|item| {
            let container = &item.container;
            let state = if container.running {
                "running"
            } else {
                "stopped"
            };
            let mut row = ReviewItem {
                key: container.name.clone(),
                name: container.name.clone(),
                bytes: Some(0),
                detail: format!("{}, {state}", container.image),
                reason: String::new(),
                tone: StatusTone::Neutral,
                selectable: true,
                selected: false,
                follows: Vec::new(),
            };
            match &item.action {
                ContainerAction::Recreate { name, warnings, .. } => {
                    row.reason = text::container_recreate(&container.name, name, warnings);
                    if !warnings.is_empty() {
                        row.tone = StatusTone::Warning;
                    }
                }
                ContainerAction::Skip { reason } => {
                    row.selectable = matches!(
                        reason,
                        ContainerSkip::NotSelected
                            | ContainerSkip::VolumeNotCopied {
                                reason: VolumeSkip::InUse { .. },
                                ..
                            },
                    );
                    row.reason = text::container_skip(reason);
                    row.tone = text::container_skip_tone(reason);
                }
            }
            row
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Waiting,
    Running,
    Finished(Outcome),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProgressItem {
    pub kind: ItemKind,
    pub name: String,
    pub expected_bytes: Option<u64>,
    pub bytes: u64,
    pub phase: Phase,
}

impl ProgressItem {
    pub fn row(&self) -> ui::MigrationProgress {
        let kind = match self.kind {
            ItemKind::Image => "Image",
            ItemKind::Volume => "Volume",
            ItemKind::Container => "Container",
        };
        let fraction = match self.expected_bytes {
            Some(expected) if expected > 0 => (self.bytes as f64 / expected as f64).min(1.0),
            _ => 0.0,
        };
        let (state, detail, tone) = match &self.phase {
            Phase::Waiting => ("Waiting", String::new(), StatusTone::Neutral),
            Phase::Running if self.kind == ItemKind::Container => {
                ("Creating", String::new(), StatusTone::Info)
            }
            Phase::Running => {
                let detail = match self.expected_bytes {
                    Some(expected) if expected > 0 => {
                        format!("{} of about {}", size(self.bytes), size(expected))
                    }
                    _ => size(self.bytes),
                };
                ("Copying", detail, StatusTone::Info)
            }
            Phase::Finished(outcome) => text::outcome(outcome),
        };
        ui::MigrationProgress {
            kind: kind.into(),
            name: self.name.as_str().into(),
            state: state.into(),
            detail: detail.into(),
            fraction: fraction as f32,
            active: self.phase == Phase::Running,
            tone,
        }
    }

    pub fn failed(&self) -> bool {
        matches!(self.phase, Phase::Finished(Outcome::Failed { .. }))
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Wizard {
    pub images: Vec<ReviewItem>,
    pub volumes: Vec<ReviewItem>,
    pub containers: Vec<ReviewItem>,
    pub free_bytes: Option<u64>,
    /// Docker Desktop has settings Wisp can take over.
    pub settings_work: bool,
    pub apply_settings: bool,
    /// config.json names Docker Desktop's credential helper.
    pub credentials: bool,
    pub switch_credentials: bool,
    pub progress: Vec<ProgressItem>,
}

pub fn settings_work(settings: Option<&SettingsPlan>) -> bool {
    settings.is_some_and(|s| !s.daemon.is_empty() || s.resources.apply)
}

impl Wizard {
    pub fn planned(&mut self, review: &Review) {
        self.images = image_items(&review.plan);
        self.volumes = volume_items(&review.plan);
        self.containers = container_items(&review.plan);
        self.free_bytes = review.free_bytes;
        self.settings_work = settings_work(review.settings.as_ref().ok());
        self.apply_settings = self.settings_work;
        self.credentials = review.credentials;
        self.switch_credentials = review.credentials;
        self.progress.clear();
    }

    fn list(&mut self, kind: ItemKind) -> &mut Vec<ReviewItem> {
        match kind {
            ItemKind::Image => &mut self.images,
            ItemKind::Volume => &mut self.volumes,
            ItemKind::Container => &mut self.containers,
        }
    }

    /// Ticks or clears one item; items the plan cannot copy stay as they are.
    pub fn toggle(&mut self, kind: ItemKind, index: usize, selected: bool) -> Option<&ReviewItem> {
        let item = self.list(kind).get_mut(index)?;
        if !item.selectable {
            return None;
        }
        item.selected = selected;
        Some(item)
    }

    fn selected(&self) -> impl Iterator<Item = &ReviewItem> {
        self.images
            .iter()
            .chain(&self.volumes)
            .chain(&self.containers)
            .filter(|item| item.selected)
    }

    /// Unticked volumes the run copies all the same, for the ticked containers that keep
    /// their data in them (GH-170, GH-186).
    fn implied(&self) -> impl Iterator<Item = &ReviewItem> {
        let containers: Vec<&str> = self
            .containers
            .iter()
            .filter(|item| item.selected)
            .map(|item| item.key.as_str())
            .collect();
        self.volumes.iter().filter(move |item| {
            !item.selected
                && item
                    .follows
                    .iter()
                    .any(|container| containers.contains(&container.as_str()))
        })
    }

    pub fn choices(&self) -> Choices {
        let keys = |items: &[ReviewItem]| {
            items
                .iter()
                .filter(|item| item.selected)
                .map(|item| item.key.clone())
                .collect()
        };
        Choices {
            images: keys(&self.images),
            volumes: keys(&self.volumes),
            containers: keys(&self.containers),
            settings: self.apply_settings && self.settings_work,
            credentials: self.switch_credentials && self.credentials,
        }
    }

    pub fn space(&self) -> Space {
        Space {
            needed_bytes: self
                .selected()
                .chain(self.implied())
                .filter_map(|item| item.bytes)
                .sum(),
            free_bytes: self.free_bytes,
        }
    }

    pub fn has_work(&self) -> bool {
        self.selected().next().is_some()
            || (self.apply_settings && self.settings_work)
            || (self.switch_credentials && self.credentials)
    }

    pub fn can_start(&self) -> bool {
        self.has_work() && self.space().is_enough()
    }

    pub fn space_summary(&self) -> ui::MigrationSummary {
        text::space(self.space(), self.has_work())
    }

    pub fn count(&self, kind: ItemKind) -> String {
        let items = match kind {
            ItemKind::Image => &self.images,
            ItemKind::Volume => &self.volumes,
            ItemKind::Container => &self.containers,
        };
        let selected = items.iter().filter(|item| item.selected).count();
        let implied = match kind {
            ItemKind::Volume => self.implied().count(),
            _ => 0,
        };
        match implied {
            0 => format!("{selected} of {} selected", items.len()),
            _ => format!(
                "{selected} of {} selected, {implied} more with {}",
                items.len(),
                if implied == 1 {
                    "its container"
                } else {
                    "their containers"
                },
            ),
        }
    }

    pub fn running(&mut self, work: Vec<WorkItem>) {
        self.progress = work
            .into_iter()
            .map(|item| ProgressItem {
                kind: item.kind,
                name: item.name,
                expected_bytes: item.expected_bytes,
                bytes: 0,
                phase: Phase::Waiting,
            })
            .collect();
    }

    /// Applies one step of the run; the index of the row it changed.
    pub fn progress(&mut self, progress: ItemProgress) -> Option<usize> {
        let (kind, name) = match &progress {
            ItemProgress::Started { kind, name, .. }
            | ItemProgress::Bytes { kind, name, .. }
            | ItemProgress::Finished { kind, name, .. } => (*kind, name.clone()),
        };
        let index = self
            .progress
            .iter()
            .position(|item| item.kind == kind && item.name == name)?;
        let item = &mut self.progress[index];
        match progress {
            ItemProgress::Started { expected_bytes, .. } => {
                item.expected_bytes = expected_bytes;
                item.bytes = 0;
                item.phase = Phase::Running;
            }
            ItemProgress::Bytes { bytes, .. } => item.bytes = bytes,
            ItemProgress::Finished { outcome, .. } => item.phase = Phase::Finished(outcome),
        }
        Some(index)
    }

    pub fn running_summary(&self) -> ui::MigrationSummary {
        let done = self
            .progress
            .iter()
            .filter(|item| matches!(item.phase, Phase::Finished(_)))
            .count();
        let current = self
            .progress
            .iter()
            .find(|item| item.phase == Phase::Running)
            .map(|item| {
                let verb = if item.kind == ItemKind::Container {
                    "Creating"
                } else {
                    "Copying"
                };
                format!("{verb} {}", item.name)
            });
        ui::MigrationSummary {
            title: format!("Migrating: {done} of {} done", self.progress.len()).into(),
            detail: match current {
                Some(current) => {
                    format!("{current}. Keep Docker Desktop running until the migration finishes.")
                }
                None => "Keep Docker Desktop running until the migration finishes.".to_owned(),
            }
            .into(),
            tone: StatusTone::Info,
        }
    }

    /// Rows a cancelled or stopped run left running go back to waiting.
    pub fn stopped(&mut self) {
        for item in &mut self.progress {
            if item.phase == Phase::Running {
                item.phase = Phase::Waiting;
            }
        }
    }
}
