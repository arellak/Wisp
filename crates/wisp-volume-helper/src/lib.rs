//! Helper containers that give access to a Docker volume without running anything. They are
//! created but never started and serve `GET` and `PUT /containers/{id}/archive` for the volume
//! mounted at [`MOUNT_DIR`]. Shared by the GUI's volume export and import and by `wisp migrate`
//! (GH-101).
//!
//! The helper's image is one the engine already has, preferably one without `VOLUME`s. The
//! `VOLUME`s of any other are covered with tmpfs mounts, so creating the helper adds no
//! anonymous volume, and the helper is removed with `v=true`, which removes anonymous volumes
//! only.

use std::{collections::HashMap, future::Future};

use bollard::{
    models::{ContainerCreateBody, HostConfig, ImageInspect, Mount, MountType, MountVolumeOptions},
    query_parameters::RemoveContainerOptions,
};

/// Where the helper mounts the volume, without the leading slash.
pub const MOUNT_NAME: &str = "wisp-vol";
pub const MOUNT_DIR: &str = "/wisp-vol";
/// The entrypoint of a container that must never start; no image has it.
const NO_ENTRYPOINT: &str = "/wisp-none";

/// The image helper containers are created from. Containers that never start need no usable
/// root filesystem, so any local image serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperImage {
    pub reference: String,
    /// The image's `VOLUME` paths, which the helper covers with tmpfs mounts.
    pub covered: Vec<String>,
}

impl HelperImage {
    /// An image without `VOLUME`s, such as one imported for the helper.
    pub fn plain(reference: impl Into<String>) -> Self {
        Self {
            reference: reference.into(),
            covered: Vec::new(),
        }
    }

    pub fn from_inspect(reference: impl Into<String>, inspect: &ImageInspect) -> Self {
        let covered = inspect
            .config
            .as_ref()
            .and_then(|config| config.volumes.as_ref())
            .into_iter()
            .flatten()
            .filter(|path| path.trim_end_matches('/') != MOUNT_DIR)
            .cloned()
            .collect();
        Self {
            reference: reference.into(),
            covered,
        }
    }

    /// The smallest image without `VOLUME`s, else the smallest image at all. `images` are IDs
    /// from the smallest image up; `inspect` answers `None` for an image that is gone.
    pub async fn pick<E, F, Fut>(
        images: impl IntoIterator<Item = String>,
        mut inspect: F,
    ) -> Result<Option<Self>, E>
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<Option<ImageInspect>, E>>,
    {
        let mut fallback = None;
        for id in images {
            let Some(inspected) = inspect(id.clone()).await? else {
                continue;
            };
            let helper = Self::from_inspect(id, &inspected);
            if helper.covered.is_empty() {
                return Ok(Some(helper));
            }
            fallback.get_or_insert(helper);
        }
        Ok(fallback)
    }
}

/// A helper container for one volume.
#[derive(Debug, Clone, Copy)]
pub struct HelperSpec<'a> {
    pub image: &'a HelperImage,
    pub volume: &'a str,
    pub read_only: bool,
    /// Marks the helper, so a leftover is recognisable.
    pub label: (&'a str, &'a str),
}

impl HelperSpec<'_> {
    /// The body of `POST /containers/create`. Without `copyUIDGID` on the archive calls the
    /// daemon keeps the numeric owners and modes from the tar, the volume root included.
    pub fn body(&self) -> ContainerCreateBody {
        let (label, value) = self.label;
        ContainerCreateBody {
            image: Some(self.image.reference.clone()),
            entrypoint: Some(vec![NO_ENTRYPOINT.to_owned()]),
            labels: Some(HashMap::from([(label.to_owned(), value.to_owned())])),
            network_disabled: Some(true),
            host_config: Some(HostConfig {
                network_mode: Some("none".to_owned()),
                mounts: Some(vec![Mount {
                    typ: Some(MountType::VOLUME),
                    source: Some(self.volume.to_owned()),
                    target: Some(MOUNT_DIR.to_owned()),
                    read_only: Some(self.read_only),
                    volume_options: Some(MountVolumeOptions {
                        no_copy: Some(true),
                        ..MountVolumeOptions::default()
                    }),
                    ..Mount::default()
                }]),
                tmpfs: (!self.image.covered.is_empty()).then(|| {
                    self.image
                        .covered
                        .iter()
                        .map(|path| (path.clone(), String::new()))
                        .collect()
                }),
                ..HostConfig::default()
            }),
            ..ContainerCreateBody::default()
        }
    }
}

/// Removes a helper and the anonymous volumes it may hold; named volumes stay.
pub fn remove_options() -> RemoveContainerOptions {
    RemoveContainerOptions {
        v: true,
        force: true,
        link: false,
    }
}

#[cfg(test)]
mod tests {
    use bollard::models::ImageConfig;

    use super::*;

    fn image(volumes: &[&str]) -> ImageInspect {
        ImageInspect {
            config: Some(ImageConfig {
                volumes: (!volumes.is_empty())
                    .then(|| volumes.iter().map(|v| (*v).to_owned()).collect()),
                ..ImageConfig::default()
            }),
            ..ImageInspect::default()
        }
    }

    async fn pick(images: &[(&str, &[&str])]) -> Option<HelperImage> {
        let images: Vec<(String, ImageInspect)> = images
            .iter()
            .map(|(id, volumes)| ((*id).to_owned(), image(volumes)))
            .collect();
        let ids: Vec<String> = images.iter().map(|(id, _)| id.clone()).collect();
        HelperImage::pick(ids, |id| {
            let found = images
                .iter()
                .find(|(known, _)| *known == id)
                .map(|(_, inspect)| inspect.clone());
            async move { Ok::<_, ()>(found) }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_smallest_image_without_volumes_wins() {
        let picked = pick(&[("redis", &["/data"]), ("busybox", &[]), ("alpine", &[])]).await;
        assert_eq!(picked, Some(HelperImage::plain("busybox")));
    }

    #[tokio::test]
    async fn without_such_an_image_the_smallest_one_gets_its_volumes_covered() {
        let picked = pick(&[
            ("redis", &["/data"]),
            ("postgres", &["/var/lib/postgresql/data"]),
        ])
        .await
        .unwrap();
        assert_eq!(picked.reference, "redis");
        assert_eq!(picked.covered, ["/data"]);
        assert_eq!(pick(&[]).await, None);
    }

    #[test]
    fn a_volume_at_the_mount_dir_needs_no_cover() {
        let helper = HelperImage::from_inspect("x", &image(&["/wisp-vol/", "/data"]));
        assert_eq!(helper.covered, ["/data"]);
    }

    #[test]
    fn the_body_covers_volumes_with_tmpfs_and_never_starts() {
        let image = HelperImage {
            reference: "sha256:abc".to_owned(),
            covered: vec!["/data".to_owned()],
        };
        let body = HelperSpec {
            image: &image,
            volume: "pgdata",
            read_only: true,
            label: ("dev.wisp.test", "1"),
        }
        .body();
        let host = body.host_config.unwrap();
        assert_eq!(
            host.tmpfs,
            Some(HashMap::from([("/data".to_owned(), String::new())])),
        );
        let mount = &host.mounts.unwrap()[0];
        assert_eq!(mount.source.as_deref(), Some("pgdata"));
        assert_eq!(mount.target.as_deref(), Some(MOUNT_DIR));
        assert_eq!(mount.read_only, Some(true));
        assert_eq!(body.entrypoint, Some(vec![NO_ENTRYPOINT.to_owned()]));
        assert_eq!(host.network_mode.as_deref(), Some("none"));

        let plain = HelperSpec {
            image: &HelperImage::plain("busybox"),
            volume: "v",
            read_only: false,
            label: ("dev.wisp.test", "1"),
        }
        .body();
        assert_eq!(plain.host_config.unwrap().tmpfs, None);
        assert!(remove_options().v);
    }
}
