//! Executes a [`Plan`]: images first, so the target has a base for its helper containers,
//! then the earlier copies `--overwrite` replaces, so their volumes are free, then volumes,
//! then the containers that use both. Every item's transition is saved to the state file
//! before the next starts.
//! The caller holds the [`crate::state::MigrationLock`] for the whole run.

use std::{
    fmt,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tracing::warn;

use crate::{
    containers::{ContainerJob, ContainerOutcome, ContainerSkip},
    engine::Engine,
    error::MigrateError,
    images::{ImageJob, ImageOutcome},
    plan::{ContainerAction, ImageAction, ImageSkip, Plan, VolumeAction, VolumeSkip},
    state::{ContainerRecord, ImageRecord, ItemStatus, MigrationState, StateFile, VolumeRecord},
    volumes::{HelperImage, Prepare, Prepared, VolumeJob},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Image,
    Volume,
    Container,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Copied {
        bytes: u64,
        #[serde(serialize_with = "seconds")]
        elapsed: Duration,
    },
    Tagged {
        tags: Vec<String>,
    },
    /// A stopped copy of a container.
    Created {
        name: String,
    },
    /// The target changed after the plan, and the item is left alone.
    Skipped {
        reason: SkipReason,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SkipReason {
    Image(ImageSkip),
    Volume(VolumeSkip),
    Container(ContainerSkip),
}

impl SkipReason {
    /// The target has the item already, so skipping it leaves nothing undone.
    pub fn is_on_target(&self) -> bool {
        matches!(
            self,
            Self::Image(ImageSkip::OnTarget)
                | Self::Volume(VolumeSkip::AlreadyMigrated)
                | Self::Container(ContainerSkip::Recreated { .. }),
        )
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Image(reason) => reason.fmt(f),
            Self::Volume(reason) => reason.fmt(f),
            Self::Container(reason) => reason.fmt(f),
        }
    }
}

fn seconds<S: serde::Serializer>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(duration.as_secs_f64())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Progress<'a> {
    Started {
        kind: ItemKind,
        name: &'a str,
        index: usize,
        total: usize,
        expected_bytes: Option<u64>,
    },
    Bytes {
        kind: ItemKind,
        name: &'a str,
        bytes: u64,
    },
    Finished {
        kind: ItemKind,
        name: &'a str,
        outcome: &'a Outcome,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ItemReport {
    pub kind: ItemKind,
    pub name: String,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct Totals {
    pub items: usize,
    pub bytes: u64,
    #[serde(serialize_with = "seconds")]
    pub elapsed: Duration,
}

impl Totals {
    fn add(&mut self, bytes: u64, elapsed: Duration) {
        self.items += 1;
        self.bytes += bytes;
        self.elapsed += elapsed;
    }

    /// Bytes per second over the time spent streaming.
    pub fn throughput(&self) -> Option<f64> {
        let seconds = self.elapsed.as_secs_f64();
        (seconds > 0.0).then(|| self.bytes as f64 / seconds)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Report {
    pub items: Vec<ItemReport>,
    pub images: Totals,
    pub volumes: Totals,
    /// Helper containers and images an interrupted earlier run left behind.
    pub removed_leftovers: usize,
}

impl Report {
    pub fn failed(&self) -> usize {
        self.items
            .iter()
            .filter(|item| matches!(item.outcome, Outcome::Failed { .. }))
            .count()
    }

    /// Items left alone because something on the target stood in the way.
    pub fn skipped(&self) -> usize {
        self.items
            .iter()
            .filter(
                |item| matches!(&item.outcome, Outcome::Skipped { reason } if !reason.is_on_target()),
            )
            .count()
    }
}

pub struct Migration<'a> {
    pub source: &'a Engine,
    pub target: &'a Engine,
    pub state_file: &'a StateFile,
    pub state: MigrationState,
    pub run_id: String,
    /// See [`crate::stall::STALL_TIMEOUT`].
    pub stall_timeout: Duration,
}

fn failed(error: &MigrateError) -> Outcome {
    Outcome::Failed {
        error: error.to_string(),
    }
}

pub fn new_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{:x}{:x}", nanos & 0xffff_ffff_ffff, std::process::id())
}

impl Migration<'_> {
    /// Removes helper containers and images that an interrupted run left on either engine.
    pub async fn remove_leftovers(&self) -> Result<usize, MigrateError> {
        Ok(self.source.remove_helpers().await? + self.target.remove_helpers().await?)
    }

    /// Item failures land in the report; only a state file that cannot be written stops it.
    pub async fn execute(
        &mut self,
        plan: &Plan,
        observer: &(dyn Fn(Progress<'_>) + Sync),
    ) -> Result<Report, MigrateError> {
        let mut report = Report {
            removed_leftovers: self.remove_leftovers().await?,
            ..Report::default()
        };
        self.images(plan, observer, &mut report).await?;
        let removed = self.remove_copies(plan, observer, &mut report).await?;
        self.volumes(plan, observer, &mut report).await?;
        self.containers(plan, &removed, observer, &mut report)
            .await?;
        Ok(report)
    }

    /// Earlier copies that are replaced; a copy that cannot be removed fails its container.
    /// Returns the source IDs of the containers that may be created again.
    async fn remove_copies(
        &mut self,
        plan: &Plan,
        observer: &(dyn Fn(Progress<'_>) + Sync),
        report: &mut Report,
    ) -> Result<Vec<String>, MigrateError> {
        let job = ContainerJob {
            source: self.source,
            target: self.target,
        };
        let mut removed = Vec::new();
        for item in plan.containers_to_recreate() {
            let ContainerAction::Recreate {
                replaces: Some(copy),
                ..
            } = &item.action
            else {
                continue;
            };
            let container = &item.container;
            match job.remove_copy(copy).await {
                Ok(()) => {
                    self.state.containers.remove(&container.id);
                    self.state_file.save(&self.state)?;
                    removed.push(container.id.clone());
                }
                Err(error) => {
                    let outcome = failed(&error);
                    observer(Progress::Finished {
                        kind: ItemKind::Container,
                        name: &container.name,
                        outcome: &outcome,
                    });
                    report.items.push(ItemReport {
                        kind: ItemKind::Container,
                        name: container.name.clone(),
                        outcome,
                    });
                }
            }
        }
        Ok(removed)
    }

    /// Stopped copies only: nothing is ever started.
    async fn containers(
        &mut self,
        plan: &Plan,
        removed: &[String],
        observer: &(dyn Fn(Progress<'_>) + Sync),
        report: &mut Report,
    ) -> Result<(), MigrateError> {
        let work: Vec<_> = plan
            .containers_to_recreate()
            .filter(|item| match &item.action {
                ContainerAction::Recreate {
                    replaces: Some(_), ..
                } => removed.contains(&item.container.id),
                _ => true,
            })
            .collect();
        let job = ContainerJob {
            source: self.source,
            target: self.target,
        };
        for (index, item) in work.iter().enumerate() {
            let ContainerAction::Recreate {
                name: target_name, ..
            } = &item.action
            else {
                continue;
            };
            let container = &item.container;
            let name = container.name.as_str();
            observer(Progress::Started {
                kind: ItemKind::Container,
                name,
                index,
                total: work.len(),
                expected_bytes: None,
            });
            let images = &self.state.images;
            let image_id = |id: &str| {
                images
                    .get(id)
                    .filter(|record| record.status == ItemStatus::Done)
                    .and_then(|record| record.target_id.clone())
            };
            let failed_now = |volume: &str| {
                report.items.iter().any(|item| {
                    item.kind == ItemKind::Volume
                        && item.name == volume
                        && matches!(item.outcome, Outcome::Failed { .. })
                })
            };
            let failed_volume = container.volumes.iter().find(|volume| {
                plan.volumes_to_copy().any(|p| p.volume.name == **volume)
                    && (failed_now(volume)
                        || self
                            .state
                            .volumes
                            .get(*volume)
                            .is_none_or(|record| record.status != ItemStatus::Done))
            });
            let result = match failed_volume {
                Some(volume) => Ok(ContainerOutcome::Skipped(ContainerSkip::VolumeNotReady {
                    volume: volume.clone(),
                })),
                None => {
                    job.recreate(&container.id, target_name, &container.volumes, image_id)
                        .await
                }
            };
            let record = |status, target_id, error| ContainerRecord {
                status,
                name: target_name.clone(),
                target_id,
                error,
            };
            let outcome = match result {
                Ok(ContainerOutcome::Created { id, name }) => {
                    self.record_container(&container.id, record(ItemStatus::Done, Some(id), None))?;
                    Outcome::Created { name }
                }
                Ok(ContainerOutcome::Skipped(reason)) => Outcome::Skipped {
                    reason: SkipReason::Container(reason),
                },
                Err(error) => {
                    self.record_container(
                        &container.id,
                        record(ItemStatus::Failed, None, Some(error.to_string())),
                    )?;
                    failed(&error)
                }
            };
            observer(Progress::Finished {
                kind: ItemKind::Container,
                name,
                outcome: &outcome,
            });
            report.items.push(ItemReport {
                kind: ItemKind::Container,
                name: name.to_owned(),
                outcome,
            });
        }
        Ok(())
    }

    async fn images(
        &mut self,
        plan: &Plan,
        observer: &(dyn Fn(Progress<'_>) + Sync),
        report: &mut Report,
    ) -> Result<(), MigrateError> {
        let work: Vec<_> = plan
            .images
            .iter()
            .filter(|p| !matches!(p.action, ImageAction::Skip { .. }))
            .collect();
        for (index, item) in work.iter().enumerate() {
            let image = &item.image;
            let name = image.display_name();
            observer(Progress::Started {
                kind: ItemKind::Image,
                name: &name,
                index,
                total: work.len(),
                expected_bytes: (item.action == ImageAction::Copy).then_some(image.size),
            });
            let refs: Vec<String> = image.tags().map(str::to_owned).collect();
            let previous = self.state.images.get(&image.id).cloned();
            self.record_image(&image.id, ItemStatus::InProgress, &refs, 0, None, None)?;
            let started = Instant::now();
            let job = ImageJob {
                source: self.source,
                target: self.target,
                same_ids: !plan.source.containerd_store && !plan.target.containerd_store,
                overwrite: plan.overwrite,
                platform: (plan.source.containerd_store
                    && plan.source.api_at_least(1, 48)
                    && !plan.target.arch.is_empty())
                .then(|| plan.target.platform_json()),
                stall: self.stall_timeout,
            };
            let result = match &item.action {
                ImageAction::Copy => {
                    let on_bytes = |bytes| {
                        observer(Progress::Bytes {
                            kind: ItemKind::Image,
                            name: &name,
                            bytes,
                        });
                    };
                    job.copy(image, &on_bytes).await
                }
                ImageAction::Tag { tags } => job.tag(image, tags).await,
                ImageAction::Skip { .. } => continue,
            };
            let outcome = match result {
                Ok(ImageOutcome::Copied { bytes, target_id }) => {
                    let elapsed = started.elapsed();
                    report.images.add(bytes, elapsed);
                    self.record_image(
                        &image.id,
                        ItemStatus::Done,
                        &refs,
                        bytes,
                        Some(target_id),
                        None,
                    )?;
                    Outcome::Copied { bytes, elapsed }
                }
                Ok(ImageOutcome::Tagged { tags }) => {
                    self.record_image(
                        &image.id,
                        ItemStatus::Done,
                        &refs,
                        0,
                        Some(image.id.clone()),
                        None,
                    )?;
                    Outcome::Tagged { tags }
                }
                Ok(ImageOutcome::Skipped(reason)) => {
                    self.restore_image(&image.id, previous)?;
                    Outcome::Skipped {
                        reason: SkipReason::Image(reason),
                    }
                }
                Err(error) => {
                    let outcome = failed(&error);
                    self.record_image(
                        &image.id,
                        ItemStatus::Failed,
                        &refs,
                        0,
                        None,
                        Some(&error.to_string()),
                    )?;
                    outcome
                }
            };
            observer(Progress::Finished {
                kind: ItemKind::Image,
                name: &name,
                outcome: &outcome,
            });
            report.items.push(ItemReport {
                kind: ItemKind::Image,
                name,
                outcome,
            });
        }
        Ok(())
    }

    async fn volumes(
        &mut self,
        plan: &Plan,
        observer: &(dyn Fn(Progress<'_>) + Sync),
        report: &mut Report,
    ) -> Result<(), MigrateError> {
        let work: Vec<_> = plan.volumes_to_copy().collect();
        if work.is_empty() {
            return Ok(());
        }
        let helpers = match self.helpers().await {
            Ok(helpers) => helpers,
            Err(error) => {
                for item in &work {
                    report.items.push(ItemReport {
                        kind: ItemKind::Volume,
                        name: item.volume.name.clone(),
                        outcome: Outcome::Failed {
                            error: error.to_string(),
                        },
                    });
                }
                return Ok(());
            }
        };
        let (source_image, target_image) = &helpers;
        let (source, target, run_id, stall) = (
            self.source,
            self.target,
            self.run_id.clone(),
            self.stall_timeout,
        );
        for (index, item) in work.iter().enumerate() {
            let volume = &item.volume;
            let name = volume.name.as_str();
            observer(Progress::Started {
                kind: ItemKind::Volume,
                name,
                index,
                total: work.len(),
                expected_bytes: volume.size,
            });
            let job = VolumeJob {
                source,
                target,
                source_image,
                target_image,
                run_id: &run_id,
                stall,
            };
            let previous = self.state.volumes.get(name).cloned();
            let mode = match item.action {
                VolumeAction::Replace { resume: true } => Prepare::Resume {
                    created_at: previous
                        .as_ref()
                        .and_then(|record| record.target_created_at.as_deref()),
                },
                VolumeAction::Replace { resume: false } => Prepare::Overwrite,
                _ => Prepare::New,
            };
            let started = Instant::now();
            let outcome = match job.prepare_target(volume, mode).await {
                Ok(Prepared::Created { created_at }) => {
                    let mut record = VolumeRecord {
                        status: ItemStatus::InProgress,
                        created_by_migration: true,
                        target_created_at: created_at,
                        bytes: 0,
                        manifest: None,
                        error: None,
                    };
                    self.record_volume(name, record.clone())?;
                    let on_bytes = |bytes| {
                        observer(Progress::Bytes {
                            kind: ItemKind::Volume,
                            name,
                            bytes,
                        });
                    };
                    match job.transfer(volume, &on_bytes).await {
                        Ok(copy) => {
                            record.status = ItemStatus::Done;
                            record.bytes = copy.bytes;
                            record.manifest = Some(copy.manifest.digest);
                            self.record_volume(name, record)?;
                            let elapsed = started.elapsed();
                            report.volumes.add(copy.bytes, elapsed);
                            Outcome::Copied {
                                bytes: copy.bytes,
                                elapsed,
                            }
                        }
                        Err(error) => {
                            record.status = ItemStatus::Failed;
                            record.error = Some(error.to_string());
                            self.record_volume(name, record)?;
                            failed(&error)
                        }
                    }
                }
                Ok(Prepared::Exists) => Outcome::Skipped {
                    reason: SkipReason::Volume(VolumeSkip::ExistsOnTarget),
                },
                Err(error) => {
                    match previous {
                        Some(record) if record.status == ItemStatus::Done => {}
                        previous => {
                            let mut record = previous.unwrap_or(VolumeRecord {
                                status: ItemStatus::Failed,
                                created_by_migration: false,
                                target_created_at: None,
                                bytes: 0,
                                manifest: None,
                                error: None,
                            });
                            record.status = ItemStatus::Failed;
                            record.error = Some(error.to_string());
                            self.record_volume(name, record)?;
                        }
                    }
                    failed(&error)
                }
            };
            observer(Progress::Finished {
                kind: ItemKind::Volume,
                name,
                outcome: &outcome,
            });
            report.items.push(ItemReport {
                kind: ItemKind::Volume,
                name: name.to_owned(),
                outcome,
            });
        }
        for (engine, image) in [(self.source, source_image), (self.target, target_image)] {
            if let Err(error) = image.release(engine).await {
                warn!(%error, "cannot remove the helper image; the next run removes it");
            }
        }
        Ok(())
    }

    async fn helpers(&self) -> Result<(HelperImage, HelperImage), MigrateError> {
        let source = HelperImage::on_source(self.source).await?;
        let target = HelperImage::on_target(self.target, &self.run_id).await?;
        Ok((source, target))
    }

    fn record_image(
        &mut self,
        id: &str,
        status: ItemStatus,
        refs: &[String],
        bytes: u64,
        target_id: Option<String>,
        error: Option<&str>,
    ) -> Result<(), MigrateError> {
        self.state.images.insert(
            id.to_owned(),
            ImageRecord {
                status,
                refs: refs.to_vec(),
                bytes,
                target_id,
                error: error.map(str::to_owned),
            },
        );
        self.state_file.save(&self.state)
    }

    fn restore_image(
        &mut self,
        id: &str,
        previous: Option<ImageRecord>,
    ) -> Result<(), MigrateError> {
        match previous {
            Some(record) => self.state.images.insert(id.to_owned(), record),
            None => self.state.images.remove(id),
        };
        self.state_file.save(&self.state)
    }

    fn record_container(&mut self, id: &str, record: ContainerRecord) -> Result<(), MigrateError> {
        self.state.containers.insert(id.to_owned(), record);
        self.state_file.save(&self.state)
    }

    fn record_volume(&mut self, name: &str, record: VolumeRecord) -> Result<(), MigrateError> {
        self.state.volumes.insert(name.to_owned(), record);
        self.state_file.save(&self.state)
    }
}
