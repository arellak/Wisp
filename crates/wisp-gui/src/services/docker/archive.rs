//! Volume export and import through a helper container that is created but never started,
//! shared with the volume copy of `wisp migrate` (#57, see [`wisp_volume_helper`]):
//! `GET /containers/{id}/archive` reads the volume as a tar stream, `PUT .../archive` writes one
//! into it. No process runs in the engine, and without `copyUIDGID` the daemon keeps the
//! numeric owners and modes from the tar.

pub mod contents;

use std::{
    ffi::OsString,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use bollard::{
    Docker, body_full, body_try_stream,
    errors::Error as DockerError,
    query_parameters::{
        CreateContainerOptions, CreateImageOptions, DownloadFromContainerOptions,
        InspectImageOptions, ListImagesOptions, RemoveImageOptions, RemoveVolumeOptions,
        UploadToContainerOptions,
    },
};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, info, warn};
use wisp_volume_helper::{HelperImage, HelperSpec, MOUNT_DIR, remove_options};

use super::api::ApiError;

/// Marks helper containers and images, so a leftover is recognisable.
pub const HELPER_LABEL: &str = "dev.wisp.volume-helper";
const HELPER_REPO: &str = "wisp-volume-helper";
const HELPER_TAG: &str = "empty";
const HELPER_IMAGE: &str = "wisp-volume-helper:empty";
/// A tar archive with no entries: `docker import` turns it into an empty image.
const EMPTY_TAR: [u8; 1024] = [0; 1024];
const CHUNK: usize = 256 * 1024;
const CLONE_LABEL: &str = "dev.wisp.clone-id";

fn check_target(
    volume: &bollard::models::Volume,
    target: &str,
    marker: &str,
) -> Result<(), ApiError> {
    if volume.name != target || volume.labels.get(CLONE_LABEL).map(String::as_str) != Some(marker) {
        return Err(ApiError::VolumeConflict);
    }
    Ok(())
}

fn check_emptiable(
    volume: &bollard::models::Volume,
    name: &str,
    created: &str,
) -> Result<(), ApiError> {
    let seen = volume
        .created_at
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    if volume.name != name || seen != created {
        return Err(ApiError::VolumeChanged);
    }
    if volume.driver != "local" || !volume.options.is_empty() {
        return Err(ApiError::VolumeNotEmptiable);
    }
    Ok(())
}

fn exists(path: &Path) -> ApiError {
    file_error("replace", path)(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "a file exists there already",
    ))
}

fn file_error(action: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> ApiError {
    let path = path.to_owned();
    move |source| ApiError::File {
        action,
        path,
        source,
    }
}

/// A new file next to `path` that only this export writes to; it is deleted unless the
/// export publishes it.
fn staging_file(path: &Path) -> std::io::Result<NamedTempFile> {
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let mut prefix = OsString::from(".");
    prefix.push(path.file_name().unwrap_or_default());
    prefix.push(".");
    tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".part")
        .tempfile_in(folder)
}

struct Helper {
    container: String,
    imported_image: bool,
}

pub struct VolumeArchive {
    docker: Docker,
}

pub struct Exported {
    pub created: String,
    pub size: u64,
    pub digest: String,
}

pub(crate) fn hex(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl VolumeArchive {
    pub fn new(docker: Docker) -> Self {
        Self { docker }
    }

    /// Docker resolves a volume by name when it creates the helper. Compare
    /// creation metadata again while the helper holds the mount, before transferring data.
    async fn verified_helper(
        &self,
        name: &str,
        before: &bollard::models::Volume,
        read_only: bool,
    ) -> Result<Helper, ApiError> {
        if before.name != name {
            return Err(ApiError::VolumeChanged);
        }
        let helper = self.helper(name, read_only).await?;
        let error = match self.docker.inspect_volume(name).await {
            Ok(after)
                if after.name == name
                    && after.created_at == before.created_at
                    && after.driver == before.driver
                    && after.labels == before.labels
                    && after.options == before.options =>
            {
                return Ok(helper);
            }
            Ok(_) => ApiError::VolumeChanged,
            Err(error) => error.into(),
        };
        self.release(helper).await;
        Err(error)
    }

    /// Docker's volume create can return an existing volume. Use the unique
    /// read-only helper ID as a receipt and check it again after pinning the
    /// destination with the second helper, before sending any bytes.
    pub async fn clone_volume(&self, source: &str, target: &str) -> Result<u64, ApiError> {
        if source == target || target.is_empty() {
            return Err(ApiError::VolumeConflict);
        }
        let before = self.docker.inspect_volume(source).await?;
        let reader = self.verified_helper(source, &before, true).await?;
        let result = self.copy_to_new(&reader.container, target).await;
        self.release(reader).await;
        result
    }

    async fn copy_to_new(&self, reader: &str, target: &str) -> Result<u64, ApiError> {
        let created = self
            .docker
            .create_volume(bollard::models::VolumeCreateRequest {
                name: Some(target.to_owned()),
                driver: Some("local".to_owned()),
                labels: Some([(CLONE_LABEL.to_owned(), reader.to_owned())].into()),
                ..Default::default()
            })
            .await?;
        check_target(&created, target, reader)?;
        let writer = self.helper(target, false).await?;
        let result = async {
            check_target(&self.docker.inspect_volume(target).await?, target, reader)?;
            let bytes = Arc::new(AtomicU64::new(0));
            let count = bytes.clone();
            let archive = self
                .docker
                .download_from_container(
                    reader,
                    Some(DownloadFromContainerOptions {
                        path: format!("{MOUNT_DIR}/."),
                    }),
                )
                .map_err(std::io::Error::other)
                .inspect_ok(move |chunk| {
                    count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                });
            let options = UploadToContainerOptions {
                path: MOUNT_DIR.to_owned(),
                no_overwrite_dir_non_dir: Some("true".to_owned()),
                copy_uidgid: None,
            };
            self.docker
                .upload_to_container(&writer.container, Some(options), body_try_stream(archive))
                .await?;
            Ok(bytes.load(Ordering::Relaxed))
        }
        .await;
        self.release(writer).await;
        result
    }

    /// Empties a plain local volume by removing it and creating it again with the same name and
    /// labels, so Compose still recognises it. `created` is the creation time the user saw when
    /// confirming. Docker refuses to remove a volume that any container references, stopped ones
    /// included, which keeps a mounted volume untouched.
    pub async fn empty_volume(&self, name: &str, created: &str) -> Result<(), ApiError> {
        let before = self.docker.inspect_volume(name).await?;
        check_emptiable(&before, name, created)?;
        match self
            .docker
            .remove_volume(name, None::<RemoveVolumeOptions>)
            .await
        {
            Err(DockerError::DockerResponseServerError {
                status_code: 409, ..
            }) => return Err(ApiError::VolumeInUse),
            result => result?,
        }
        let recreated = self
            .docker
            .create_volume(bollard::models::VolumeCreateRequest {
                name: Some(name.to_owned()),
                driver: Some(before.driver.clone()),
                labels: Some(before.labels.clone()),
                ..Default::default()
            })
            .await?;
        // CreatedAt has whole seconds only, so a volume emptied within its first second keeps it.
        if recreated.labels != before.labels {
            return Err(ApiError::VolumeConflict);
        }
        info!(volume = name, "emptied a volume");
        Ok(())
    }

    /// Writes the volume to `path`. An existing file there is replaced only with `replace`.
    pub async fn export(&self, volume: &str, path: &Path, replace: bool) -> Result<u64, ApiError> {
        let bytes = self
            .export_checked(volume, path, replace, None, None)
            .await?
            .size;
        info!(volume, bytes, path = %path.display(), "exported a volume");
        Ok(bytes)
    }

    /// Scheduled exports never replace another file. Only a complete, bounded tar may
    /// displace an older backup during retention.
    pub async fn backup(
        &self,
        volume: &str,
        path: &Path,
        limit: u64,
        expected_created: Option<&str>,
    ) -> Result<Exported, ApiError> {
        self.export_checked(volume, path, false, Some(limit), expected_created)
            .await
    }

    async fn export_checked(
        &self,
        volume: &str,
        path: &Path,
        replace: bool,
        limit: Option<u64>,
        expected_created: Option<&str>,
    ) -> Result<Exported, ApiError> {
        if !replace && tokio::fs::try_exists(path).await.unwrap_or(false) {
            return Err(exists(path));
        }
        let details = self.docker.inspect_volume(volume).await?;
        let created = details
            .created_at
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        if limit.is_some() && (created.is_empty() || expected_created.is_some_and(|s| s != created))
        {
            return Err(file_error("verify volume", path)(std::io::Error::other(
                "volume identity changed or unavailable",
            )));
        }
        let helper = self.verified_helper(volume, &details, true).await?;
        let result = self.download(&helper.container, path, replace, limit).await;
        self.release(helper).await;
        let (size, digest) = result?;
        Ok(Exported {
            size,
            digest,
            created,
        })
    }

    pub async fn snapshot(
        &self,
        volume: &str,
    ) -> std::io::Result<super::files::explorer::Snapshot> {
        use super::files::{Action, Files, Response};
        let before = self
            .docker
            .inspect_volume(volume)
            .await
            .map_err(std::io::Error::other)?;
        let helper = self
            .verified_helper(volume, &before, true)
            .await
            .map_err(std::io::Error::other)?;
        let result = Files::default()
            .run(
                self.docker.clone(),
                helper.container.clone(),
                MOUNT_DIR.to_owned(),
                Action::Explore,
            )
            .await;
        self.release(helper).await;
        match result? {
            Response::Snapshot(view) => Ok(view),
            _ => Err(std::io::Error::other("Missing volume snapshot")),
        }
    }

    pub async fn import(&self, volume: &str, path: &Path) -> Result<u64, ApiError> {
        let file = tokio::fs::File::open(path)
            .await
            .map_err(file_error("open", path))?;
        let before = match self.docker.inspect_volume(volume).await {
            Ok(existing) => existing,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                // Docker also returns success if another request created this name first.
                use std::hash::{BuildHasher, RandomState};
                const LABEL: &str = "dev.wisp.restore-id";
                let marker = format!("{:016x}", RandomState::new().hash_one(volume));
                let created = self
                    .docker
                    .create_volume(bollard::models::VolumeCreateRequest {
                        name: Some(volume.to_owned()),
                        labels: Some([(LABEL.to_owned(), marker.clone())].into()),
                        ..Default::default()
                    })
                    .await?;
                if created.labels.get(LABEL) != Some(&marker) {
                    return Err(ApiError::VolumeConflict);
                }
                created
            }
            Err(error) => return Err(error.into()),
        };
        let helper = self.verified_helper(volume, &before, false).await?;
        let result = self.upload(&helper.container, file).await;
        self.release(helper).await;
        let bytes = result?;
        info!(volume, bytes, path = %path.display(), "imported a volume");
        Ok(bytes)
    }

    async fn download(
        &self,
        container: &str,
        path: &Path,
        replace: bool,
        limit: Option<u64>,
    ) -> Result<(u64, String), ApiError> {
        let staging = staging_file(path).map_err(file_error("create", path))?;
        let partial = staging.path().to_owned();
        let mut file = tokio::fs::File::from_std(
            staging
                .as_file()
                .try_clone()
                .map_err(file_error("create", &partial))?,
        );
        let mut archive = self.docker.download_from_container(
            container,
            Some(DownloadFromContainerOptions {
                path: format!("{MOUNT_DIR}/."),
            }),
        );
        let mut bytes = 0u64;
        let mut digest = limit.map(|_| Sha256::new());
        let mut trailer = 0usize;
        while let Some(chunk) = archive.next().await {
            let chunk = chunk?;
            bytes += chunk.len() as u64;
            if limit.is_some_and(|limit| bytes > limit) {
                return Err(file_error("write", path)(std::io::Error::other(
                    "backup size limit reached",
                )));
            }
            if let Some(digest) = &mut digest {
                digest.update(&chunk);
                let zeros = chunk
                    .iter()
                    .rev()
                    .take(1024)
                    .take_while(|&&b| b == 0)
                    .count();
                trailer = if zeros == chunk.len() {
                    (trailer + zeros).min(1024)
                } else {
                    zeros
                };
            }
            file.write_all(&chunk)
                .await
                .map_err(file_error("write", &partial))?;
        }
        if limit.is_some() && (trailer < 1024 || !bytes.is_multiple_of(512)) {
            return Err(file_error("verify", path)(std::io::Error::other(
                "incomplete tar archive",
            )));
        }
        file.flush().await.map_err(file_error("write", &partial))?;
        file.sync_all()
            .await
            .map_err(file_error("write", &partial))?;
        drop(file);
        let published = if replace {
            staging.persist(path)
        } else {
            staging.persist_noclobber(path)
        };
        match published {
            Ok(_) => Ok((bytes, digest.map(hex).unwrap_or_default())),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(exists(path))
            }
            Err(error) => Err(file_error("write", path)(error.error)),
        }
    }

    async fn upload(&self, container: &str, file: tokio::fs::File) -> Result<u64, ApiError> {
        let read = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&read);
        let chunks = stream::try_unfold(file, |mut file| async move {
            let mut buffer = vec![0u8; CHUNK];
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                return Ok(None);
            }
            buffer.truncate(n);
            Ok(Some((Bytes::from(buffer), file)))
        })
        .inspect_ok(move |chunk| {
            counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        });
        let options = UploadToContainerOptions {
            path: MOUNT_DIR.to_owned(),
            no_overwrite_dir_non_dir: Some("true".to_owned()),
            copy_uidgid: None,
        };
        self.docker
            .upload_to_container(container, Some(options), body_try_stream(chunks))
            .await?;
        Ok(read.load(Ordering::Relaxed))
    }

    /// A local image, preferably one without `VOLUME`s. An engine without images gets an empty
    /// imported one, removed again afterwards.
    async fn helper_image(&self) -> Result<(HelperImage, bool), ApiError> {
        let mut images = self
            .docker
            .list_images(Some(ListImagesOptions::default()))
            .await?;
        images.sort_by_key(|image| image.size);
        let ids = images.into_iter().map(|image| image.id);
        let docker = &self.docker;
        let picked = HelperImage::pick(ids, |id| async move {
            match docker.inspect_image(&id, None::<InspectImageOptions>).await {
                Ok(image) => Ok(Some(image)),
                Err(DockerError::DockerResponseServerError {
                    status_code: 404, ..
                }) => Ok(None),
                Err(error) => Err(error),
            }
        })
        .await?;
        if let Some(image) = picked {
            return Ok((image, false));
        }
        let options = CreateImageOptions {
            from_src: Some("-".to_owned()),
            repo: Some(HELPER_REPO.to_owned()),
            tag: Some(HELPER_TAG.to_owned()),
            changes: vec![format!("LABEL {HELPER_LABEL}=1")],
            ..CreateImageOptions::default()
        };
        self.docker
            .create_image(
                Some(options),
                Some(body_full(Bytes::from_static(&EMPTY_TAR))),
                None,
            )
            .try_collect::<Vec<_>>()
            .await?;
        Ok((HelperImage::plain(HELPER_IMAGE), true))
    }

    async fn helper(&self, volume: &str, read_only: bool) -> Result<Helper, ApiError> {
        let (image, imported_image) = self.helper_image().await?;
        let body = HelperSpec {
            image: &image,
            volume,
            read_only,
            label: (HELPER_LABEL, "1"),
        }
        .body();
        let options = CreateContainerOptions {
            name: None,
            platform: String::new(),
        };
        let created = match self.docker.create_container(Some(options), body).await {
            Ok(created) => created,
            Err(error) => {
                if imported_image {
                    self.remove_image().await;
                }
                return Err(error.into());
            }
        };
        debug!(
            id = %created.id,
            volume,
            read_only,
            covered = ?image.covered,
            "volume helper created",
        );
        Ok(Helper {
            container: created.id,
            imported_image,
        })
    }

    async fn release(&self, helper: Helper) {
        if let Err(error) = self
            .docker
            .remove_container(&helper.container, Some(remove_options()))
            .await
        {
            warn!(%error, id = helper.container, "cannot remove a volume helper container");
        }
        if helper.imported_image {
            self.remove_image().await;
        }
    }

    async fn remove_image(&self) {
        if let Err(error) = self
            .docker
            .remove_image(HELPER_IMAGE, None::<RemoveImageOptions>, None)
            .await
        {
            warn!(%error, "cannot remove the volume helper image");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_writes_only_to_the_destination_created_for_this_request() {
        let mut volume = bollard::models::Volume {
            name: "copy".to_owned(),
            ..Default::default()
        };
        assert!(check_target(&volume, "copy", "request").is_err());
        volume
            .labels
            .insert(CLONE_LABEL.to_owned(), "request".to_owned());
        assert!(check_target(&volume, "copy", "request").is_ok());
        assert!(check_target(&volume, "other", "request").is_err());
        assert!(check_target(&volume, "copy", "another").is_err());
    }

    #[test]
    fn only_the_confirmed_plain_local_volume_can_be_emptied() {
        let mut volume = bollard::models::Volume {
            name: "data".to_owned(),
            driver: "local".to_owned(),
            ..Default::default()
        };
        assert!(check_emptiable(&volume, "data", "").is_ok());
        assert!(matches!(
            check_emptiable(&volume, "other", ""),
            Err(ApiError::VolumeChanged),
        ));
        assert!(matches!(
            check_emptiable(&volume, "data", "2026-10-15T12:00:00Z"),
            Err(ApiError::VolumeChanged),
        ));
        volume
            .options
            .insert("device".to_owned(), "/srv/data".to_owned());
        assert!(matches!(
            check_emptiable(&volume, "data", ""),
            Err(ApiError::VolumeNotEmptiable),
        ));
        volume.options.clear();
        volume.driver = "nfs".to_owned();
        assert!(matches!(
            check_emptiable(&volume, "data", ""),
            Err(ApiError::VolumeNotEmptiable),
        ));
    }

    #[test]
    fn exports_stage_in_a_new_file_next_to_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("data.tar");
        std::fs::write(dir.path().join("data.tar.part"), b"unrelated").unwrap();
        let first = staging_file(&target).unwrap();
        let second = staging_file(&target).unwrap();
        assert_eq!(first.path().parent(), Some(dir.path()));
        assert_ne!(first.path(), second.path());
        let name = first
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with(".data.tar.") && name.ends_with(".part"),
            "{name}",
        );
        drop((first, second));
        assert_eq!(
            std::fs::read(dir.path().join("data.tar.part")).unwrap(),
            b"unrelated",
        );
    }
}
