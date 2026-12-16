//! The bind sources on Windows drives of dockerd's containers.

use std::{collections::HashSet, path::PathBuf};

use serde::Deserialize;

use super::batch::Roots;

/// Stopped containers too, so a start can tell whether it has to wait for its sources.
pub const LIST_PATH: &str = "/containers/json?all=1";
/// `{"type":["container"],"event":["create","start","die","destroy","rename"]}`, URL-encoded.
pub const EVENTS_PATH: &str = "/events?filters=%7B%22type%22%3A%5B%22container%22%5D%2C%22event%22%3A%5B%22create%22%2C%22start%22%2C%22die%22%2C%22destroy%22%2C%22rename%22%5D%7D";

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Listed {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub names: Option<Vec<String>>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    mounts: Option<Vec<Mount>>,
}

impl Listed {
    /// Created, running, restarting or paused: its processes may watch files now or soon.
    pub fn is_active(&self) -> bool {
        matches!(
            self.state.as_str(),
            "created" | "running" | "restarting" | "paused",
        )
    }

    /// Its bind sources under the drive mount root, as guest paths.
    pub fn drive_sources(&self, mount_root: &str) -> Vec<String> {
        drive_sources(self.mounts.as_deref().unwrap_or_default(), mount_root)
    }
}

/// A full ID returned by Docker on create, safe to insert directly into a GET path.
pub fn is_full_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Only accept an inspection with resolved mounts. HostConfig alone can omit binds
/// inherited through VolumesFrom. Missing fields fall back to the normal listing.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Inspected {
    id: String,
    mounts: Vec<Mount>,
}

impl Inspected {
    pub fn sources_for(&self, id: &str, mount_root: &str) -> Option<Vec<String>> {
        // A 64-digit name may have matched instead of an ID.
        if self.id != id
            || self
                .mounts
                .iter()
                .any(|m| m.kind == "bind" && m.source.as_deref().is_none_or(str::is_empty))
        {
            return None;
        }
        Some(drive_sources(&self.mounts, mount_root))
    }
}

fn drive_sources(mounts: &[Mount], mount_root: &str) -> Vec<String> {
    mounts
        .iter()
        .filter(|m| m.kind == "bind")
        .filter_map(|m| m.source.as_deref())
        .filter(|source| windows_path(source, mount_root).is_some())
        .map(str::to_owned)
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    #[serde(rename = "Type")]
    kind: String,
    #[serde(default)]
    source: Option<String>,
}

/// The outermost of the given drive bind sources; a source inside another one is covered by
/// the outer watch.
pub fn bind_roots<'a>(sources: impl IntoIterator<Item = &'a str>, mount_root: &str) -> Roots {
    let mut roots = Roots::new();
    for source in sources {
        if let Some(windows) = windows_path(source, mount_root) {
            roots.insert(windows, source.to_owned());
        }
    }
    // Probe each path's ancestors instead of comparing every root to every other root.
    let all: HashSet<String> = roots.values().cloned().collect();
    roots.retain(|_, guest| {
        !guest
            .match_indices('/')
            .any(|(i, _)| all.contains(&guest[..i]))
    });
    roots
}

/// `/mnt/c/src/app` → `C:\src\app`, for a clean path on a drive mount only.
pub fn windows_path(guest: &str, mount_root: &str) -> Option<PathBuf> {
    let mut parts = guest.strip_prefix(mount_root)?.split('/');
    let drive = parts.next()?;
    let letter = drive
        .chars()
        .next()
        .filter(|c| drive.len() == 1 && c.is_ascii_alphabetic())?;
    let mut path = PathBuf::from(format!("{}:\\", letter.to_ascii_uppercase()));
    for part in parts {
        if matches!(part, "" | "." | "..")
            || part.ends_with(['.', ' '])
            || part.contains(['\\', ':', '\0'])
        {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_lowercase_docker_id_can_be_used_in_an_inspection_path() {
        let id = "abcdef01".repeat(8);
        assert!(is_full_id(&id));
        assert!(!is_full_id(&id[..12]));
        assert!(!is_full_id(&id.to_uppercase()));
        assert!(!is_full_id(&format!("{id}/json")));
        assert!(!is_full_id(&format!("/{}", &id[1..])));
        assert!(!is_full_id(&"g".repeat(64)));
    }

    #[test]
    fn inspections_require_a_matching_id_and_resolved_mounts() {
        let id = "a".repeat(64);
        let inspected: Inspected = serde_json::from_value(serde_json::json!({
            "Id": id,
            "State": {"Status": "created"},
            "HostConfig": {"Binds": [], "VolumesFrom": ["parent"]},
            "Mounts": [
                {"Type": "bind", "Source": "/mnt/c/inherited"},
                {"Type": "volume", "Source": "/mnt/c/volume"},
                {"Type": "bind", "Source": "/var/run/docker.sock"},
            ],
        }))
        .unwrap();
        assert_eq!(
            inspected.sources_for(&id, "/mnt/").unwrap(),
            ["/mnt/c/inherited"],
        );
        assert!(inspected.sources_for(&"b".repeat(64), "/mnt/").is_none());
        let incomplete: Inspected = serde_json::from_value(serde_json::json!({
            "Id": id,
            "Mounts": [{"Type": "bind"}],
        }))
        .unwrap();
        assert!(incomplete.sources_for(&id, "/mnt/").is_none());
        let incomplete = serde_json::json!({"Id": id});
        assert!(serde_json::from_value::<Inspected>(incomplete).is_err());
    }

    #[test]
    fn a_parent_added_last_only_subsumes_descendants_on_its_own_drive() {
        let roots = bind_roots(
            [
                "/mnt/c/project",
                "/mnt/d/project",
                "/mnt/c/project/code",
                "/mnt/c",
            ],
            "/mnt/",
        );
        assert_eq!(
            roots.values().map(String::as_str).collect::<Vec<_>>(),
            ["/mnt/c", "/mnt/d/project"],
        );
    }

    #[test]
    fn only_clean_drive_paths_map_to_windows() {
        assert_eq!(
            windows_path("/mnt/c/src/my app", "/mnt/"),
            Some(PathBuf::from(r"C:\src\my app")),
        );
        assert_eq!(windows_path("/mnt/d", "/mnt/"), Some(PathBuf::from(r"D:\")));
        assert_eq!(windows_path("/c/src", "/"), Some(PathBuf::from(r"C:\src")));
        for guest in [
            "/mnt/wsl/Ubuntu",
            "/mnt/c/../etc",
            "/mnt/c/a/./b",
            "/mnt/c/a//b",
            "/mnt/c/D:\\x",
            "/var/run/docker.sock",
            "/mnt/cc/x",
        ] {
            assert_eq!(windows_path(guest, "/mnt/"), None, "{guest}");
        }
    }

    #[test]
    fn nested_and_foreign_sources_are_left_out() {
        let containers: Vec<Listed> = serde_json::from_value(serde_json::json!([
            {"Id": "a", "State": "running", "Mounts": [
                {"Type": "bind", "Source": "/mnt/c/app"},
                {"Type": "bind", "Source": "/mnt/c/app/src"},
                {"Type": "volume", "Source": "/var/lib/docker/volumes/x/_data"},
                {"Type": "bind", "Source": "/var/run/docker.sock"},
            ]},
            {"Id": "b", "State": "created", "Mounts": [{"Type": "bind", "Source": "/mnt/c/apples"}]},
            {"Id": "c", "State": "exited", "Mounts": [{"Type": "bind", "Source": "/mnt/d/old"}]},
            {"Mounts": null},
            {},
        ]))
        .unwrap();
        assert_eq!(
            containers[0].drive_sources("/mnt/"),
            ["/mnt/c/app", "/mnt/c/app/src"],
        );
        let sources: Vec<String> = containers
            .iter()
            .filter(|c| c.is_active())
            .flat_map(|c| c.drive_sources("/mnt/"))
            .collect();
        let roots = bind_roots(sources.iter().map(String::as_str), "/mnt/");
        assert_eq!(
            roots.into_iter().collect::<Vec<_>>(),
            [
                (PathBuf::from(r"C:\app"), "/mnt/c/app".to_owned()),
                (PathBuf::from(r"C:\apples"), "/mnt/c/apples".to_owned()),
            ],
        );
    }
}
