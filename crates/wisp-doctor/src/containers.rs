use std::{
    collections::BTreeSet,
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{docker_api, facts::BindMounts};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Container {
    mounts: Option<Vec<Mount>>,
    ports: Option<Vec<crate::ports::Port>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    #[serde(rename = "Type")]
    kind: String,
    source: Option<String>,
}

pub(crate) async fn probe(
    pipe: &str,
    threshold_mib: Option<u32>,
) -> Option<(Option<BindMounts>, crate::facts::PublishedPorts)> {
    let stream = docker_api::open(pipe).await.ok()?;
    let response = docker_api::get(stream, "/containers/json").await.ok()?;
    let containers: Vec<Container> = serde_json::from_slice(&response.body).ok()?;
    let ports = containers.iter().flat_map(|c| c.ports.iter().flatten());
    let (mounts, published) =
        tokio::join!(scan(&containers, threshold_mib), crate::ports::probe(ports),);
    Some((mounts, published))
}

async fn scan(containers: &[Container], threshold_mib: Option<u32>) -> Option<BindMounts> {
    let threshold_mib = threshold_mib?;
    if threshold_mib == 0 {
        return Some(BindMounts {
            threshold_mib,
            large: 0,
            incomplete: false,
        });
    }
    let paths = sources(containers);
    tokio::task::spawn_blocking(move || measure(paths, threshold_mib))
        .await
        .ok()
}

fn sources(containers: &[Container]) -> BTreeSet<PathBuf> {
    containers
        .iter()
        .flat_map(|c| c.mounts.iter().flatten())
        .filter(|m| m.kind == "bind")
        .filter_map(|m| drive_path(m.source.as_deref()?))
        .collect()
}

fn drive_path(source: &str) -> Option<PathBuf> {
    let mut parts = source.strip_prefix("/mnt/")?.split('/');
    let drive = parts.next()?;
    if drive.len() != 1 || !drive.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let mut path = PathBuf::from(format!("{}:\\", drive.to_ascii_uppercase()));
    for part in parts {
        if part.is_empty() || part.ends_with(['.', ' ']) || part.contains(['\\', ':', '\0']) {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

fn link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn measure(paths: BTreeSet<PathBuf>, threshold_mib: u32) -> BindMounts {
    let mut result = BindMounts {
        threshold_mib,
        large: 0,
        incomplete: false,
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut remaining = 50_000;
    for root in paths {
        // A junction above the source can redirect the entire scan.
        if root
            .ancestors()
            .skip(1)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .any(|parent| {
                Instant::now() >= deadline
                    || fs::symlink_metadata(parent).map_or(true, |m| link(&m))
            })
        {
            result.incomplete = true;
            continue;
        }
        let mut bytes = 0u64;
        let mut pending = vec![root];
        while let Some(path) = pending.pop() {
            if Instant::now() >= deadline || remaining == 0 {
                result.incomplete = true;
                return result;
            }
            remaining -= 1;
            let Ok(meta) = fs::symlink_metadata(&path) else {
                result.incomplete = true;
                continue;
            };
            if link(&meta) {
                result.incomplete = true;
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                if bytes >= u64::from(threshold_mib) * 1024 * 1024 {
                    result.large += 1;
                    break;
                }
            } else if meta.is_dir() {
                let Ok(entries) = fs::read_dir(path) else {
                    result.incomplete = true;
                    continue;
                };
                for entry in entries {
                    if Instant::now() >= deadline || pending.len() >= remaining {
                        result.incomplete = true;
                        break;
                    }
                    match entry {
                        Ok(entry) => pending.push(entry.path()),
                        Err(_) => result.incomplete = true,
                    }
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckId, Status, evaluate, fixtures::healthy};

    #[test]
    fn only_distinct_drive_binds_are_scanned() {
        let containers: Vec<Container> = serde_json::from_str(
            r#"[
            {"Mounts":[{"Type":"volume","Source":"/mnt/c/ignored"},
                       {"Type":"bind","Source":"/mnt/c/my app"},
                       {"Type":"bind","Source":"/mnt/wsl/Ubuntu"},
                       {"Type":"bind","Source":"/mnt/c/../other"},
                       {"Type":"bind","Source":"/mnt/c/D:\\other"}]},
            {"Mounts":[{"Type":"bind","Source":"/mnt/c/my app"}]},
            {"Mounts":null}, {}
        ]"#,
        )
        .unwrap();
        assert_eq!(
            sources(&containers),
            BTreeSet::from([PathBuf::from("C:\\").join("my app")]),
        );
    }

    #[test]
    fn sums_nested_files_per_source_and_warns_at_configured_threshold() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("nested")).unwrap();
        for name in ["first", "nested/second"] {
            fs::File::create(dir.path().join(name))
                .unwrap()
                .set_len(512 * 1024)
                .unwrap();
        }
        let loaded = wisp_core::Config::parse(
            "[docker]\nbind_mount_warn_mib = 1",
            std::path::Path::new("config.toml"),
        )
        .unwrap();
        assert!(loaded.unknown_keys.is_empty());
        let status = |limit| {
            let mut facts = healthy();
            facts.bind_mounts = Some(measure(BTreeSet::from([dir.path().to_owned()]), limit));
            evaluate(&facts)
                .into_iter()
                .find(|c| c.id == CheckId::BindMounts)
                .unwrap()
                .status
        };
        assert_eq!(
            status(loaded.config.docker.bind_mount_warn_mib),
            Status::Warn,
        );
        assert_eq!(status(2), Status::Ok);
    }

    #[tokio::test]
    async fn disabled_scan_needs_no_engine() {
        assert_eq!(scan(&[], Some(0)).await.unwrap().threshold_mib, 0);
    }

    #[test]
    fn missing_sources_are_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        assert!(measure(BTreeSet::from([dir.path().join("missing")]), 1).incomplete);
    }
}
