//! A volume is copied as a tar stream between two helper containers that are created but
//! never started: `GET /containers/{src}/archive` on the source, `PUT .../archive` on the
//! target. No process runs in either engine. Without `copyUIDGID` the daemon keeps the
//! numeric owners and modes from the tar, the volume root included.
//!
//! The source stays as it was: its helper is made from an image it already has, preferably
//! one without `VOLUME`s; the `VOLUME`s of any other are covered with tmpfs mounts so that
//! no anonymous volume is created, and the helper is removed with `v=true`, which removes
//! anonymous volumes only. Nothing is ever imported into the source.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use bollard::{
    body_try_stream,
    models::{
        ContainerCreateBody, HostConfig, Mount, MountType, MountVolumeOptions, VolumeCreateRequest,
    },
    query_parameters::{
        CreateContainerOptions, CreateImageOptions, DownloadFromContainerOptions,
        RemoveVolumeOptions, UploadToContainerOptions,
    },
};
use futures_util::{Stream, StreamExt, TryStreamExt};
use tracing::{debug, warn};

use crate::{
    MIGRATION_LABEL,
    engine::Engine,
    error::MigrateError,
    inventory::{Inventory, Volume},
    manifest::{ChunkReader, Manifest, manifest_of},
};

const MOUNT_DIR: &str = "wisp-vol";
const HELPER_REPO: &str = "wisp-migrate-helper";
/// A tar archive with no entries: `docker import` turns it into an empty image on the target.
const EMPTY_TAR: [u8; 1024] = [0; 1024];

/// The image helper containers are created from. Containers that never start need no
/// usable root filesystem, so any local image serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperImage {
    pub reference: String,
    /// The image's `VOLUME` paths, which the helper covers with tmpfs mounts.
    pub covered: Vec<String>,
    /// Imported by this run, on the target only, and removed again afterwards.
    pub imported: bool,
}

impl HelperImage {
    /// An image the source already has. The source is only read, so without one its volumes
    /// cannot be copied.
    pub async fn on_source(engine: &Engine) -> Result<Self, MigrateError> {
        let inventory = engine.inventory().await?;
        Self::pick(engine, &inventory)
            .await?
            .ok_or(MigrateError::NoHelperImage)
    }

    /// An image of the target without `VOLUME`s, else an empty one imported for this run.
    pub async fn on_target(engine: &Engine, run_id: &str) -> Result<Self, MigrateError> {
        let inventory = engine.inventory().await?;
        if let Some(helper) = Self::pick(engine, &inventory).await?
            && helper.covered.is_empty()
        {
            return Ok(helper);
        }
        let tag = format!("run-{run_id}");
        let options = CreateImageOptions {
            from_src: Some("-".to_owned()),
            repo: Some(HELPER_REPO.to_owned()),
            tag: Some(tag.clone()),
            changes: vec![format!("LABEL {MIGRATION_LABEL}={run_id}")],
            ..CreateImageOptions::default()
        };
        engine
            .api
            .create_image(
                Some(options),
                Some(bollard::body_full(bytes::Bytes::from_static(&EMPTY_TAR))),
                None,
            )
            .try_collect::<Vec<_>>()
            .await
            .map_err(engine.api_error("import the helper image"))?;
        Ok(Self {
            reference: format!("{HELPER_REPO}:{tag}"),
            covered: Vec::new(),
            imported: true,
        })
    }

    /// The smallest image without `VOLUME`s, else the smallest image at all.
    async fn pick(engine: &Engine, inventory: &Inventory) -> Result<Option<Self>, MigrateError> {
        let mut fallback = None;
        for image in inventory.images_by_size() {
            let Some(inspected) = engine.inspect_image(&image.id).await? else {
                continue;
            };
            let covered: Vec<String> = inspected
                .config
                .and_then(|config| config.volumes)
                .unwrap_or_default()
                .into_iter()
                .filter(|path| path.trim_end_matches('/') != format!("/{MOUNT_DIR}"))
                .collect();
            let helper = Self {
                reference: image.id.clone(),
                covered,
                imported: false,
            };
            if helper.covered.is_empty() {
                return Ok(Some(helper));
            }
            fallback.get_or_insert(helper);
        }
        Ok(fallback)
    }

    pub async fn release(&self, engine: &Engine) -> Result<(), MigrateError> {
        if self.imported {
            engine.remove_image(&self.reference).await?;
        }
        Ok(())
    }
}

/// How the target volume may be prepared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prepare<'a> {
    /// The volume must not exist yet.
    New,
    /// Replace the volume an earlier run created, if it is still that one.
    Resume { created_at: Option<&'a str> },
    /// `--overwrite`: replace whatever is there.
    Overwrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prepared {
    Created {
        created_at: Option<String>,
    },
    /// A volume of the name is on the target and is not the migration's to replace.
    Exists,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeCopy {
    pub bytes: u64,
    pub manifest: Manifest,
}

pub struct VolumeJob<'a> {
    pub source: &'a Engine,
    pub target: &'a Engine,
    pub source_image: &'a HelperImage,
    pub target_image: &'a HelperImage,
    pub run_id: &'a str,
}

impl VolumeJob<'_> {
    /// Creates the volume on the target with the source's driver options and labels. The
    /// target is inspected right before, because creating an existing volume succeeds and
    /// would hand over a volume the user made after the plan.
    pub async fn prepare_target(
        &self,
        volume: &Volume,
        mode: Prepare<'_>,
    ) -> Result<Prepared, MigrateError> {
        let existing = self.target.inspect_volume(&volume.name).await?;
        let replace = match (mode, existing) {
            (_, None) => false,
            (Prepare::New, Some(_)) => return Ok(Prepared::Exists),
            (Prepare::Resume { created_at }, Some(found))
                if created_at.is_none() || found.created_at.as_deref() != created_at =>
            {
                return Ok(Prepared::Exists);
            }
            (Prepare::Resume { .. } | Prepare::Overwrite, Some(_)) => true,
        };
        if replace {
            self.target
                .api
                .remove_volume(&volume.name, None::<RemoveVolumeOptions>)
                .await
                .map_err(
                    self.target
                        .api_error(format!("remove volume {}", volume.name)),
                )?;
        }
        let created = self
            .target
            .api
            .create_volume(VolumeCreateRequest {
                name: Some(volume.name.clone()),
                driver: Some(volume.driver.clone()),
                driver_opts: Some(volume.options.clone().into_iter().collect()),
                labels: Some(volume.labels.clone().into_iter().collect()),
                ..VolumeCreateRequest::default()
            })
            .await
            .map_err(
                self.target
                    .api_error(format!("create volume {}", volume.name)),
            )?;
        Ok(Prepared::Created {
            created_at: created.created_at,
        })
    }

    /// Copies the data into the volume [`Self::prepare_target`] made and compares the
    /// checksum manifests of both sides.
    pub async fn transfer(
        &self,
        volume: &Volume,
        on_bytes: &(dyn Fn(u64) + Sync),
    ) -> Result<VolumeCopy, MigrateError> {
        let source_helper = self
            .helper(self.source, self.source_image, volume, true)
            .await?;
        let target_helper = match self
            .helper(self.target, self.target_image, volume, false)
            .await
        {
            Ok(id) => id,
            Err(error) => {
                cleanup(self.source, &source_helper).await;
                return Err(error);
            }
        };
        let result = self
            .stream(volume, &source_helper, &target_helper, on_bytes)
            .await;
        cleanup(self.source, &source_helper).await;
        cleanup(self.target, &target_helper).await;
        result
    }

    async fn helper(
        &self,
        engine: &Engine,
        image: &HelperImage,
        volume: &Volume,
        read_only: bool,
    ) -> Result<String, MigrateError> {
        let side = if read_only { "src" } else { "dst" };
        let body = ContainerCreateBody {
            image: Some(image.reference.clone()),
            entrypoint: Some(vec!["/wisp-none".to_owned()]),
            labels: Some(HashMap::from([(
                MIGRATION_LABEL.to_owned(),
                self.run_id.to_owned(),
            )])),
            network_disabled: Some(true),
            host_config: Some(HostConfig {
                network_mode: Some("none".to_owned()),
                mounts: Some(vec![Mount {
                    typ: Some(MountType::VOLUME),
                    source: Some(volume.name.clone()),
                    target: Some(format!("/{MOUNT_DIR}")),
                    read_only: Some(read_only),
                    volume_options: Some(MountVolumeOptions {
                        no_copy: Some(true),
                        ..MountVolumeOptions::default()
                    }),
                    ..Mount::default()
                }]),
                tmpfs: (!image.covered.is_empty()).then(|| {
                    image
                        .covered
                        .iter()
                        .map(|path| (path.clone(), String::new()))
                        .collect()
                }),
                ..HostConfig::default()
            }),
            ..ContainerCreateBody::default()
        };
        let options = CreateContainerOptions {
            name: None,
            platform: String::new(),
        };
        let created = engine
            .api
            .create_container(Some(options), body)
            .await
            .map_err(engine.api_error(format!("create the {side} helper for {}", volume.name)))?;
        debug!(host = %engine.host(), id = %created.id, volume = %volume.name, "helper created");
        Ok(created.id)
    }

    async fn stream(
        &self,
        volume: &Volume,
        source_helper: &str,
        target_helper: &str,
        on_bytes: &(dyn Fn(u64) + Sync),
    ) -> Result<VolumeCopy, MigrateError> {
        let streamed = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&streamed);
        let (chunks, parser) = manifest_task();
        let tar = archive(self.source, source_helper)
            .and_then(move |chunk| {
                counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                let chunks = chunks.clone();
                async move {
                    let _ = chunks.send(chunk.clone()).await;
                    Ok(chunk)
                }
            })
            .map_err(std::io::Error::other);
        let options = UploadToContainerOptions {
            path: "/".to_owned(),
            no_overwrite_dir_non_dir: Some("true".to_owned()),
            copy_uidgid: None,
        };
        let upload = self.target.streams.upload_to_container(
            target_helper,
            Some(options),
            body_try_stream(tar),
        );
        let mut upload = std::pin::pin!(upload);
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(250));
        let uploaded = loop {
            tokio::select! {
                result = &mut upload => break result,
                _ = ticker.tick() => on_bytes(streamed.load(Ordering::Relaxed)),
            }
        };
        let bytes = streamed.load(Ordering::Relaxed);
        on_bytes(bytes);
        uploaded.map_err(
            self.target
                .api_error(format!("write the data of volume {}", volume.name)),
        )?;
        let source_manifest = join_manifest(parser, &volume.name).await?;

        let (chunks, parser) = manifest_task();
        let mut copied = std::pin::pin!(archive(self.target, target_helper));
        while let Some(chunk) = copied.next().await {
            let chunk = chunk.map_err(
                self.target
                    .api_error(format!("read back volume {}", volume.name)),
            )?;
            if chunks.send(chunk).await.is_err() {
                break;
            }
        }
        drop(chunks);
        let target_manifest = join_manifest(parser, &volume.name).await?;
        if source_manifest != target_manifest {
            return Err(MigrateError::Verify {
                volume: volume.name.clone(),
                source_manifest: Box::new(source_manifest),
                target_manifest: Box::new(target_manifest),
            });
        }
        Ok(VolumeCopy {
            bytes,
            manifest: target_manifest,
        })
    }
}

fn archive(
    engine: &Engine,
    container: &str,
) -> impl Stream<Item = Result<bytes::Bytes, bollard::errors::Error>> + Send + 'static {
    engine.streams.download_from_container(
        container,
        Some(DownloadFromContainerOptions {
            path: format!("/{MOUNT_DIR}"),
        }),
    )
}

type ManifestTask = tokio::task::JoinHandle<std::io::Result<Manifest>>;

/// The parser stops at the tar's end marker, so a sender that outlives the stream does not
/// keep it waiting.
fn manifest_task() -> (tokio::sync::mpsc::Sender<bytes::Bytes>, ManifestTask) {
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    let parser = tokio::task::spawn_blocking(move || manifest_of(ChunkReader::new(rx), MOUNT_DIR));
    (tx, parser)
}

async fn join_manifest(parser: ManifestTask, volume: &str) -> Result<Manifest, MigrateError> {
    let error = |source| MigrateError::Manifest {
        volume: volume.to_owned(),
        source,
    };
    parser
        .await
        .map_err(|e| error(std::io::Error::other(e)))?
        .map_err(error)
}

async fn cleanup(engine: &Engine, id: &str) {
    if let Err(error) = engine.remove_container(id).await {
        warn!(%error, id, "cannot remove a helper container; the next run removes it");
    }
}
