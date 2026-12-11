//! Executes a [`Plan`]: images first, so the target has a base for its helper containers,
//! then volumes. Every item's transition is saved to the state file before the next starts.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tracing::warn;

use crate::{
    engine::Engine,
    error::MigrateError,
    images,
    plan::{ImageAction, Plan, VolumeAction},
    state::{ImageRecord, ItemStatus, MigrationState, StateFile, VolumeRecord},
    volumes::{HelperImage, VolumeJob},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Image,
    Volume,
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
    Failed {
        error: String,
    },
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
}

pub struct Migration<'a> {
    pub source: &'a Engine,
    pub target: &'a Engine,
    pub state_file: &'a StateFile,
    pub state: MigrationState,
    pub run_id: String,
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
        self.volumes(plan, observer, &mut report).await?;
        Ok(report)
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
            self.record_image(&image.id, ItemStatus::InProgress, &refs, 0, None)?;
            let started = Instant::now();
            let result = match &item.action {
                ImageAction::Copy => {
                    let on_bytes = |bytes| {
                        observer(Progress::Bytes {
                            kind: ItemKind::Image,
                            name: &name,
                            bytes,
                        });
                    };
                    images::copy_image(
                        self.source,
                        self.target,
                        image,
                        plan.source.containerd_store || plan.target.containerd_store,
                        &on_bytes,
                    )
                    .await
                    .map(|bytes| Outcome::Copied {
                        bytes,
                        elapsed: started.elapsed(),
                    })
                }
                ImageAction::Tag { tags } => images::tag_image(self.target, image, tags)
                    .await
                    .map(|()| Outcome::Tagged { tags: tags.clone() }),
                ImageAction::Skip { .. } => continue,
            };
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => Outcome::Failed {
                    error: error.to_string(),
                },
            };
            match &outcome {
                Outcome::Copied { bytes, elapsed } => {
                    report.images.add(*bytes, *elapsed);
                    self.record_image(&image.id, ItemStatus::Done, &refs, *bytes, None)?;
                }
                Outcome::Tagged { .. } => {
                    self.record_image(&image.id, ItemStatus::Done, &refs, 0, None)?;
                }
                Outcome::Failed { error } => {
                    self.record_image(&image.id, ItemStatus::Failed, &refs, 0, Some(error))?;
                }
            }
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
        let (source, target, run_id) = (self.source, self.target, self.run_id.clone());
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
            };
            let replace = matches!(item.action, VolumeAction::Replace { .. });
            let started = Instant::now();
            let created = job.create_target(volume, replace).await;
            let result = match created {
                Ok(()) => {
                    self.record_volume(name, ItemStatus::InProgress, true, 0, None, None)?;
                    let on_bytes = |bytes| {
                        observer(Progress::Bytes {
                            kind: ItemKind::Volume,
                            name,
                            bytes,
                        });
                    };
                    job.transfer(volume, &on_bytes).await
                }
                Err(error) => Err(error),
            };
            let created_by_migration = self.state.volume_created_by_migration(name);
            let outcome = match result {
                Ok(copy) => {
                    self.record_volume(
                        name,
                        ItemStatus::Done,
                        true,
                        copy.bytes,
                        Some(copy.manifest.digest),
                        None,
                    )?;
                    let elapsed = started.elapsed();
                    report.volumes.add(copy.bytes, elapsed);
                    Outcome::Copied {
                        bytes: copy.bytes,
                        elapsed,
                    }
                }
                Err(error) => {
                    let error = error.to_string();
                    self.record_volume(
                        name,
                        ItemStatus::Failed,
                        created_by_migration,
                        0,
                        None,
                        Some(&error),
                    )?;
                    Outcome::Failed { error }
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
        let source = HelperImage::prepare(self.source, &self.run_id).await?;
        match HelperImage::prepare(self.target, &self.run_id).await {
            Ok(target) => Ok((source, target)),
            Err(error) => {
                let _ = source.release(self.source).await;
                Err(error)
            }
        }
    }

    fn record_image(
        &mut self,
        id: &str,
        status: ItemStatus,
        refs: &[String],
        bytes: u64,
        error: Option<&str>,
    ) -> Result<(), MigrateError> {
        self.state.images.insert(
            id.to_owned(),
            ImageRecord {
                status,
                refs: refs.to_vec(),
                bytes,
                error: error.map(str::to_owned),
            },
        );
        self.state_file.save(&self.state)
    }

    fn record_volume(
        &mut self,
        name: &str,
        status: ItemStatus,
        created_by_migration: bool,
        bytes: u64,
        manifest: Option<String>,
        error: Option<&str>,
    ) -> Result<(), MigrateError> {
        self.state.volumes.insert(
            name.to_owned(),
            VolumeRecord {
                status,
                created_by_migration,
                bytes,
                manifest,
                error: error.map(str::to_owned),
            },
        );
        self.state_file.save(&self.state)
    }
}
