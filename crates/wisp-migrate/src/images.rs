//! `GET /images/get` on the source streamed straight into `POST /images/load` on the target:
//! nothing touches the disk on Windows, and memory stays at a few chunks. Tags are checked on
//! the target right before the load, because a load moves a tag away from any other image.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bollard::{
    models::ImageInspect,
    query_parameters::{ExportImagesOptions, ImportImageOptions, TagImageOptions},
};
use futures_util::{StreamExt, TryStreamExt};

use crate::{
    engine::Engine, error::MigrateError, inventory::Image, plan::ImageSkip, stall::Watchdog,
};

const LOADED_ID: &str = "Loaded image ID: ";

/// How one image moves.
pub struct ImageJob<'a> {
    pub source: &'a Engine,
    pub target: &'a Engine,
    /// Both engines name images by config digest, so an image keeps its ID.
    pub same_ids: bool,
    /// Tags may be moved away from another image on the target.
    pub overwrite: bool,
    /// The OCI platform to export from a multi-platform source image.
    pub platform: Option<String>,
    /// How long the export may send nothing.
    pub stall: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageOutcome {
    Copied { bytes: u64, target_id: String },
    Tagged { tags: Vec<String> },
    Skipped(ImageSkip),
}

/// What identifies an image across stores whose IDs differ: its layers and creation time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    layers: Vec<String>,
    created: Option<String>,
}

impl Fingerprint {
    fn of(image: &ImageInspect) -> Option<Self> {
        let layers = image.root_fs.as_ref()?.layers.clone()?;
        Some(Self {
            layers,
            created: image.created.clone(),
        })
    }
}

/// The source image as the target must show it afterwards.
struct Expected<'a> {
    image: &'a Image,
    fingerprint: Option<Fingerprint>,
    same_ids: bool,
}

impl Expected<'_> {
    fn matches(&self, found: &ImageInspect) -> bool {
        if self.same_ids {
            return found.id.as_deref() == Some(self.image.id.as_str());
        }
        self.fingerprint.is_some() && Fingerprint::of(found) == self.fingerprint
    }
}

/// Tags the target has: on this very image, or on another one.
#[derive(Debug, Default)]
struct TagCheck {
    present: Vec<String>,
    taken: Vec<String>,
}

impl ImageJob<'_> {
    async fn check_tags(
        &self,
        expected: &Expected<'_>,
        tags: &[String],
    ) -> Result<TagCheck, MigrateError> {
        let mut check = TagCheck::default();
        for tag in tags {
            match self.target.inspect_image(tag).await? {
                Some(found) if expected.matches(&found) => check.present.push(tag.clone()),
                Some(_) => check.taken.push(tag.clone()),
                None => {}
            }
        }
        Ok(check)
    }

    /// Copies one image with all its tags. `on_bytes` gets the running total of bytes.
    pub async fn copy(
        &self,
        image: &Image,
        on_bytes: &(dyn Fn(u64) + Sync),
    ) -> Result<ImageOutcome, MigrateError> {
        let tags: Vec<String> = image.tags().map(str::to_owned).collect();
        let names = if tags.is_empty() {
            vec![image.id.clone()]
        } else {
            tags.clone()
        };
        let missing = || MigrateError::Load {
            image: image.display_name(),
            reason: "it is no longer on the source".to_owned(),
        };
        let inspected = self
            .source
            .inspect_image(&names[0])
            .await?
            .ok_or_else(missing)?;
        let expected = Expected {
            image,
            fingerprint: Fingerprint::of(&inspected),
            same_ids: self.same_ids,
        };
        let check = self.check_tags(&expected, &tags).await?;
        if !check.taken.is_empty() && !self.overwrite {
            return Ok(ImageOutcome::Skipped(ImageSkip::TagTaken {
                tags: check.taken,
            }));
        }
        if !tags.is_empty() && check.present.len() == tags.len() {
            return Ok(ImageOutcome::Skipped(ImageSkip::OnTarget));
        }
        let (bytes, messages) = self.stream(image, &names, on_bytes).await?;
        let target_id = self.verify_load(&expected, &names, &messages).await?;
        Ok(ImageOutcome::Copied { bytes, target_id })
    }

    async fn stream(
        &self,
        image: &Image,
        names: &[String],
        on_bytes: &(dyn Fn(u64) + Sync),
    ) -> Result<(u64, Vec<String>), MigrateError> {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let streamed = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&streamed);
        let export_error = self
            .source
            .api_error(format!("export image {}", image.display_name()));
        let options = ExportImagesOptions {
            names: None,
            platform: self.platform.clone().map(|platform| vec![platform]),
        };
        let mut watchdog = Watchdog::new(self.stall);
        let tar = watchdog.watch(
            self.source
                .streams
                .export_images(&refs, Some(options))
                .inspect_ok(move |chunk| {
                    counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }),
        );
        let options = ImportImageOptions {
            quiet: true,
            platform: None,
        };
        let mut messages =
            std::pin::pin!(self.target.streams.import_image_stream(options, tar, None));
        let mut loaded = Vec::new();
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(250));
        loop {
            tokio::select! {
                message = messages.next() => match message {
                    Some(Ok(info)) => {
                        if let Some(stream) = info.stream {
                            loaded.push(stream.trim().to_owned());
                        }
                    }
                    Some(Err(error)) => {
                        let total = streamed.load(Ordering::Relaxed);
                        return Err(match error {
                            bollard::errors::Error::DockerStreamError { error } => {
                                MigrateError::Load {
                                    image: image.display_name(),
                                    reason: error,
                                }
                            }
                            other if total == 0 => export_error(other),
                            other => self
                                .target
                                .api_error(format!("load image {}", image.display_name()))(other),
                        });
                    }
                    None => break,
                },
                _ = ticker.tick() => {
                    let bytes = streamed.load(Ordering::Relaxed);
                    on_bytes(bytes);
                    if watchdog.stalled(bytes) {
                        return Err(MigrateError::Stalled {
                            host: self.source.host().to_string(),
                            action: format!("exporting image {}", image.display_name()),
                            seconds: watchdog.limit().as_secs(),
                        });
                    }
                }
            }
        }
        let total = streamed.load(Ordering::Relaxed);
        on_bytes(total);
        Ok((total, loaded))
    }

    /// Every name must now resolve on the target to the source's image; a tag that was there
    /// before and stayed on another image fails. Returns the image's ID on the target.
    async fn verify_load(
        &self,
        expected: &Expected<'_>,
        names: &[String],
        messages: &[String],
    ) -> Result<String, MigrateError> {
        let fail = |reason: String| MigrateError::Load {
            image: expected.image.display_name(),
            reason: format!(
                "{reason} ({})",
                if messages.is_empty() {
                    "no answer".to_owned()
                } else {
                    messages.join("; ")
                },
            ),
        };
        let lookups: Vec<String> = if expected.image.is_dangling() && !self.same_ids {
            messages
                .iter()
                .filter_map(|message| message.strip_prefix(LOADED_ID))
                .map(|id| id.trim().to_owned())
                .collect()
        } else {
            names.to_vec()
        };
        if lookups.is_empty() {
            return Err(fail("the target named no loaded image".to_owned()));
        }
        let mut target_id = None;
        for name in &lookups {
            let found = self
                .target
                .inspect_image(name)
                .await?
                .ok_or_else(|| fail(format!("{name} is missing after the load")))?;
            if !expected.matches(&found) {
                return Err(fail(format!(
                    "{name} names another image after the load ({})",
                    found.id.as_deref().unwrap_or("no ID"),
                )));
            }
            target_id = target_id.or(found.id);
        }
        target_id.ok_or_else(|| fail("the loaded image has no ID".to_owned()))
    }

    /// Adds tags to an image that is already on the target, unless they are on another one.
    pub async fn tag(&self, image: &Image, tags: &[String]) -> Result<ImageOutcome, MigrateError> {
        let expected = Expected {
            image,
            fingerprint: None,
            same_ids: true,
        };
        let check = self.check_tags(&expected, tags).await?;
        if !check.taken.is_empty() && !self.overwrite {
            return Ok(ImageOutcome::Skipped(ImageSkip::TagTaken {
                tags: check.taken,
            }));
        }
        let missing: Vec<String> = tags
            .iter()
            .filter(|tag| !check.present.contains(tag))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(ImageOutcome::Skipped(ImageSkip::OnTarget));
        }
        for tag in &missing {
            let (repo, tag_name) = split_tag(tag);
            self.target
                .api
                .tag_image(
                    &image.id,
                    Some(TagImageOptions {
                        repo: Some(repo.to_owned()),
                        tag: Some(tag_name.to_owned()),
                    }),
                )
                .await
                .map_err(
                    self.target
                        .api_error(format!("tag {} as {tag}", image.short_id())),
                )?;
        }
        Ok(ImageOutcome::Tagged { tags: missing })
    }
}

/// `registry:5000/app:1` splits at the last colon after the last slash.
pub fn split_tag(reference: &str) -> (&str, &str) {
    let name_start = reference.rfind('/').map_or(0, |i| i + 1);
    match reference[name_start..].rfind(':') {
        Some(i) => (
            &reference[..name_start + i],
            &reference[name_start + i + 1..],
        ),
        None => (reference, "latest"),
    }
}

#[cfg(test)]
mod tests {
    use bollard::models::ImageInspectRootFs;

    use super::*;

    #[test]
    fn tags_split_after_the_registry_port() {
        assert_eq!(split_tag("alpine:3.21"), ("alpine", "3.21"));
        assert_eq!(split_tag("alpine"), ("alpine", "latest"));
        assert_eq!(
            split_tag("localhost:5000/team/app:1.2"),
            ("localhost:5000/team/app", "1.2"),
        );
        assert_eq!(
            split_tag("localhost:5000/app"),
            ("localhost:5000/app", "latest"),
        );
    }

    fn inspect(id: &str, layers: &[&str], created: &str) -> ImageInspect {
        ImageInspect {
            id: Some(id.to_owned()),
            created: Some(created.to_owned()),
            root_fs: Some(ImageInspectRootFs {
                typ: "layers".to_owned(),
                layers: Some(layers.iter().map(|l| (*l).to_owned()).collect()),
            }),
            ..ImageInspect::default()
        }
    }

    #[test]
    fn images_match_by_id_or_by_layers_and_creation() {
        let image = crate::inventory::tests::image(&"1".repeat(64), &["app:1"], 1);
        let source = inspect(&image.id, &["sha256:a", "sha256:b"], "2026-01-01T00:00:00Z");
        let by_id = Expected {
            image: &image,
            fingerprint: Fingerprint::of(&source),
            same_ids: true,
        };
        assert!(by_id.matches(&source));
        assert!(!by_id.matches(&inspect("sha256:other", &["sha256:a", "sha256:b"], "x")));
        let by_layers = Expected {
            same_ids: false,
            ..by_id
        };
        assert!(by_layers.matches(&inspect(
            "sha256:other",
            &["sha256:a", "sha256:b"],
            "2026-01-01T00:00:00Z",
        )));
        assert!(!by_layers.matches(&inspect(
            "sha256:other",
            &["sha256:a"],
            "2026-01-01T00:00:00Z",
        )));
        assert!(!by_layers.matches(&inspect(
            "sha256:other",
            &["sha256:a", "sha256:b"],
            "2026-02-01T00:00:00Z",
        )));
        let unknown = Expected {
            fingerprint: None,
            ..by_layers
        };
        assert!(!unknown.matches(&source));
    }
}
