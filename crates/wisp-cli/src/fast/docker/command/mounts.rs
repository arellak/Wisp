//! Preserve Docker's distinction between -v and --mount. The Wisp relay
//! translates Windows paths and registers drive binds before starting a task.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use wisp_platform::{HostPath, HostPathKind};

#[derive(Default)]
pub(super) struct Mounts<'a> {
    targets: BTreeSet<&'a str>,
    binds: Vec<&'a str>,
    mounts: Vec<Value>,
}

fn drive_path(src: &str) -> bool {
    if !matches!(src.as_bytes(), [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic()) {
        return false;
    }
    let Ok(path) = HostPath::parse(src) else {
        return false;
    };
    matches!(path.kind(), HostPathKind::Drive { .. })
        && !src.chars().any(char::is_control)
        && !src[3..].contains([':', '*', '?', '"', '<', '>', '|'])
        && src[3..]
            .split(['\\', '/'])
            .all(|part| !part.is_empty() && !part.ends_with(['.', ' ']))
}

pub(super) fn volume_name(src: &str) -> bool {
    src.len() >= 2 && super::name(src)
}

pub(super) fn create_volume(args: &[String]) -> Option<Value> {
    let mut name = None;
    let mut driver = None;
    let mut labels = serde_json::Map::new();
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        if let Some(value) = super::option(word, &mut words, &["--driver", "-d"]) {
            if value != "local" || driver.replace(value).is_some() {
                return None;
            }
        } else if let Some(value) = super::option(word, &mut words, &["--label"]) {
            super::label(&mut labels, value)?;
        } else {
            let value = super::option(word, &mut words, &["--name"]).unwrap_or(word);
            if !volume_name(value) || name.replace(value).is_some() {
                return None;
            }
        }
    }
    let mut body = json!({"Driver": "local"});
    if let Some(name) = name {
        body["Name"] = json!(name);
    }
    if !labels.is_empty() {
        body["Labels"] = Value::Object(labels);
    }
    Some(body)
}

pub(super) fn container_path(value: &str) -> bool {
    value == "/"
        || value.strip_prefix('/').is_some_and(|path| {
            !path.contains(['\\', ':', '"'])
                && !path.chars().any(char::is_control)
                && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
        })
}

impl<'a> Mounts<'a> {
    fn target(&mut self, target: &'a str) -> Option<()> {
        if target == "/" || !container_path(target) || !self.targets.insert(target) {
            return None;
        }
        Some(())
    }

    pub(super) fn volume(&mut self, value: &'a str) -> Option<()> {
        let (spec, nocopy) = match value.rsplit_once(':')? {
            (spec, "ro" | "rw") => (spec, false),
            (spec, "nocopy" | "ro,nocopy" | "rw,nocopy" | "nocopy,ro" | "nocopy,rw") => {
                (spec, true)
            }
            _ => (value, false),
        };
        let (source, target) = spec.rsplit_once(':')?;
        if !volume_name(source) && (nocopy || !drive_path(source)) {
            return None;
        }
        self.target(target)?;
        self.binds.push(value);
        Some(())
    }

    pub(super) fn mount(&mut self, value: &'a str) -> Option<()> {
        // Leave quoted CSV and all driver-specific options to docker.exe.
        if value.contains('"') {
            return None;
        }
        let mut kind = None;
        let mut source = None;
        let mut target = None;
        let mut readonly = false;
        let mut nocopy = false;
        let mut subpath = None;
        for field in value.split(',') {
            if matches!(field, "readonly" | "ro") && !readonly {
                readonly = true;
                continue;
            }
            if field == "volume-nocopy" && !nocopy {
                nocopy = true;
                continue;
            }
            let (key, value) = field.split_once('=')?;
            if value.is_empty() || value.trim() != value {
                return None;
            }
            match key {
                "type" if kind.is_none() => kind = Some(value),
                "src" | "source" if source.is_none() => source = Some(value),
                "dst" | "destination" | "target" if target.is_none() => target = Some(value),
                "volume-subpath" if subpath.is_none() && value.split('/').all(super::name) => {
                    subpath = Some(value);
                }
                _ => return None,
            }
        }
        let (kind, source, target) = (kind?, source?, target?);
        match kind {
            "bind" if !nocopy && subpath.is_none() && drive_path(source) => {}
            "volume" if volume_name(source) => {}
            _ => return None,
        }
        self.target(target)?;
        let mut mount = json!({
            "Type": kind,
            "Source": source,
            "Target": target,
            "ReadOnly": readonly,
        });
        if nocopy {
            mount["VolumeOptions"]["NoCopy"] = json!(true);
        }
        if let Some(subpath) = subpath {
            mount["VolumeOptions"]["Subpath"] = json!(subpath);
        }
        self.mounts.push(mount);
        Some(())
    }

    pub(super) fn apply(self, host: &mut Value) {
        if !self.binds.is_empty() {
            host["Binds"] = json!(self.binds);
        }
        if !self.mounts.is_empty() {
            host["Mounts"] = Value::Array(self.mounts);
        }
    }
}
