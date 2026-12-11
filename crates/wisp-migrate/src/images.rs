//! `GET /images/get` on the source streamed straight into `POST /images/load` on the target:
//! nothing touches the disk on Windows, and memory stays at a few chunks.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use bollard::query_parameters::{ImportImageOptions, TagImageOptions};
use futures_util::{StreamExt, TryStreamExt};

use crate::{engine::Engine, error::MigrateError, inventory::Image};

/// Copies one image with all its tags and returns the bytes streamed. `on_bytes` gets the
/// running total.
pub async fn copy_image(
    source: &Engine,
    target: &Engine,
    image: &Image,
    containerd_source: bool,
    on_bytes: &(dyn Fn(u64) + Sync),
) -> Result<u64, MigrateError> {
    let names: Vec<String> = match image.tags().map(str::to_owned).collect::<Vec<_>>() {
        tags if !tags.is_empty() => tags,
        _ => vec![image.id.clone()],
    };
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let streamed = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&streamed);
    let export_error = source.api_error(format!("export image {}", image.display_name()));
    let tar = source
        .streams
        .export_images(
            &refs,
            None::<bollard::query_parameters::ExportImagesOptions>,
        )
        .inspect_ok(move |chunk| {
            counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        });
    let options = ImportImageOptions {
        quiet: true,
        platform: None,
    };
    let mut messages = std::pin::pin!(target.streams.import_image_stream(options, tar, None));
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
                        other => target.api_error(format!("load image {}", image.display_name()))(other),
                    });
                }
                None => break,
            },
            _ = ticker.tick() => on_bytes(streamed.load(Ordering::Relaxed)),
        }
    }
    let total = streamed.load(Ordering::Relaxed);
    on_bytes(total);
    let check = if containerd_source {
        &names[0]
    } else {
        &image.id
    };
    if !target.has_image(check).await? {
        return Err(MigrateError::Load {
            image: image.display_name(),
            reason: format!(
                "{check} is missing after the load ({})",
                if loaded.is_empty() {
                    "no answer".to_owned()
                } else {
                    loaded.join("; ")
                },
            ),
        });
    }
    Ok(total)
}

/// Adds tags to an image that is already on the target.
pub async fn tag_image(
    target: &Engine,
    image: &Image,
    tags: &[String],
) -> Result<(), MigrateError> {
    for tag in tags {
        let (repo, tag_name) = split_tag(tag);
        target
            .api
            .tag_image(
                &image.id,
                Some(TagImageOptions {
                    repo: Some(repo.to_owned()),
                    tag: Some(tag_name.to_owned()),
                }),
            )
            .await
            .map_err(target.api_error(format!("tag {} as {tag}", image.short_id())))?;
    }
    Ok(())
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
            ("localhost:5000/app", "latest")
        );
    }
}
