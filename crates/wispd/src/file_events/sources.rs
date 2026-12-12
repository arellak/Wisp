//! The bind sources on Windows drives of dockerd's containers.

use std::path::PathBuf;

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
        self.mounts
            .iter()
            .flatten()
            .filter(|m| m.kind == "bind")
            .filter_map(|m| m.source.as_deref())
            .filter(|source| windows_path(source, mount_root).is_some())
            .map(str::to_owned)
            .collect()
    }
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
    let all: Vec<String> = roots.values().cloned().collect();
    roots.retain(|_, guest| {
        !all.iter().any(|outer| {
            guest
                .strip_prefix(outer.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        })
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
