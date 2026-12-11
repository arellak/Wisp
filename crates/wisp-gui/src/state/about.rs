//! The About tab: the Appropriate Legal Notices (GPL-3.0 section 5(d)) with the attribution
//! NOTICE requires under section 7(b), the versions of every part, and the bundled software.

use std::{path::PathBuf, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tracing::warn;
use wisp_core::EngineState;
use wisp_ipc::{EngineVersions, PROTOCOL_VERSION};

use crate::{
    services::{browser, folder},
    state::Connection,
    ui::{AboutData, AppWindow, KeyValue, LegalDoc, LegalNotices},
};

pub const LICENSE_ID: &str = "GPL-3.0-or-later";
pub const ATTRIBUTION: &str = "Based on Wisp by arellak";
pub const PROJECT_URL: &str = "https://github.com/arellak/Wisp";
const COPYRIGHT: &str = "Copyright (C) 2026 arellak";
const WARRANTY: &str = "This program comes with ABSOLUTELY NO WARRANTY. It is free software: you \
     may redistribute and modify it under the terms of the GNU General Public License, version 3 \
     or later, with the additional term in NOTICE.";
pub const LICENSE_TEXT: &str = include_str!("../../../../LICENSE");
pub const NOTICE_TEXT: &str = include_str!("../../../../NOTICE");
pub const NOTICES_FILE: &str = "THIRD_PARTY_NOTICES.md";

pub const APP: &str = "Wisp app";
pub const DAEMON: &str = "wispd";
pub const PROTOCOL: &str = "Control protocol";
pub const AGENT: &str = "wisp-agent";
pub const DOCKERD: &str = "dockerd";
pub const CONTAINERD: &str = "containerd";
pub const DISTRO: &str = "Engine distro";
const NOT_CONNECTED: &str = "not connected";
const NOT_RUNNING: &str = "engine not running";
const UNKNOWN: &str = "unknown";

/// What Wisp redistributes, as NOTICE lists it.
pub const COMPONENTS: [(&str, &str); 10] = [
    ("Moby engine (dockerd)", "Apache-2.0"),
    ("containerd", "Apache-2.0"),
    ("runc", "Apache-2.0"),
    ("Docker CLI", "Apache-2.0"),
    ("Docker Compose", "Apache-2.0"),
    ("Docker Buildx", "Apache-2.0"),
    ("docker-credential-helpers", "MIT"),
    (
        "Alpine Linux packages",
        "each package's own license, listed by apk",
    ),
    ("Slint", "GPL-3.0-only, one of its license options"),
    (
        "Rust crates in Cargo.lock",
        "MIT, Apache-2.0 and others allowed by deny.toml",
    ),
];

pub fn legal() -> LegalNotices {
    LegalNotices {
        license: format!("Wisp, licensed under {LICENSE_ID}.").into(),
        attribution: ATTRIBUTION.into(),
        attribution_url: PROJECT_URL.into(),
        copyright: COPYRIGHT.into(),
        warranty: WARRANTY.into(),
    }
}

pub fn document(doc: LegalDoc) -> &'static str {
    match doc {
        LegalDoc::License => LICENSE_TEXT,
        LegalDoc::Notice => NOTICE_TEXT,
    }
}

fn row(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: value.into(),
    }
}

pub fn initial_versions() -> Vec<KeyValue> {
    vec![
        row(APP, wisp_core::VERSION),
        row(DAEMON, NOT_CONNECTED),
        row(PROTOCOL, &PROTOCOL_VERSION.to_string()),
        row(AGENT, NOT_RUNNING),
        row(DOCKERD, NOT_RUNNING),
        row(CONTAINERD, NOT_RUNNING),
        row(DISTRO, NOT_RUNNING),
    ]
}

pub fn version_updates(versions: Option<&EngineVersions>) -> Vec<(&'static str, String)> {
    let Some(versions) = versions else {
        return [AGENT, DOCKERD, CONTAINERD]
            .map(|key| (key, NOT_RUNNING.to_owned()))
            .to_vec();
    };
    vec![
        (AGENT, versions.agent.clone()),
        (
            DOCKERD,
            versions
                .dockerd
                .clone()
                .unwrap_or_else(|| UNKNOWN.to_owned()),
        ),
        (
            CONTAINERD,
            versions
                .containerd
                .clone()
                .unwrap_or_else(|| UNKNOWN.to_owned()),
        ),
    ]
}

fn set_versions(app: &AppWindow, updates: &[(&str, String)]) {
    let versions = app.global::<AboutData>().get_versions();
    for index in 0..versions.row_count() {
        let Some(mut item) = versions.row_data(index) else {
            continue;
        };
        if let Some((_, value)) = updates.iter().find(|(key, _)| item.key == *key)
            && item.value != value.as_str()
        {
            item.value = value.as_str().into();
            versions.set_row_data(index, item);
        }
    }
}

pub fn bind(app: &AppWindow, install_dir: Option<PathBuf>) {
    let data = app.global::<AboutData>();
    data.set_legal(legal());
    data.set_versions(ModelRc::from(Rc::new(VecModel::from(initial_versions()))));
    data.set_components(ModelRc::from(Rc::new(VecModel::from(
        COMPONENTS
            .iter()
            .map(|(name, license)| row(name, license))
            .collect::<Vec<_>>(),
    ))));
    let notices = install_dir
        .map(|dir| dir.join(NOTICES_FILE))
        .filter(|path| path.is_file());
    data.set_notices_file(notices.is_some());
    data.on_document(|doc| document(doc).into());
    data.on_open_project(|| {
        if let Err(error) = browser::open_project() {
            warn!(error = %error, "cannot open the project page");
        }
    });
    data.on_open_notices_file(move || {
        if let Some(path) = &notices
            && let Err(error) = folder::open_file(path)
        {
            warn!(error = %error, path = %path.display(), "cannot open the notices");
        }
    });
}

pub fn apply_connection(app: &AppWindow, connection: &Connection) {
    let mut updates = vec![(
        DAEMON,
        connection
            .daemon_version()
            .unwrap_or(NOT_CONNECTED)
            .to_owned(),
    )];
    if connection.engine() != Some(&EngineState::Running) {
        updates.extend(version_updates(None));
        updates.push((DISTRO, NOT_RUNNING.to_owned()));
    }
    set_versions(app, &updates);
}

pub fn apply_versions(app: &AppWindow, versions: Option<&EngineVersions>) {
    set_versions(app, &version_updates(versions));
}

/// `/etc/wisp-release` of the engine distro, read while it runs.
pub fn apply_release(app: &AppWindow, release: Option<&str>) {
    set_versions(app, &[(DISTRO, release.unwrap_or(UNKNOWN).to_owned())]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_attribution_matches_notice_word_for_word() {
        assert!(NOTICE_TEXT.contains(&format!("{ATTRIBUTION} ({PROJECT_URL})")));
        assert!(NOTICE_TEXT.contains("section 7(b)"));
        assert!(LICENSE_TEXT.contains("GNU GENERAL PUBLIC LICENSE"));
        assert!(LICENSE_TEXT.contains("Version 3, 29 June 2007"));
        assert_eq!(env!("CARGO_PKG_LICENSE"), LICENSE_ID);
        assert_eq!(env!("CARGO_PKG_REPOSITORY"), PROJECT_URL);
    }

    #[test]
    fn every_bundled_component_of_notice_is_listed() {
        for name in [
            "Moby",
            "containerd",
            "runc",
            "Docker CLI",
            "Alpine",
            "Slint",
            "Cargo.lock",
        ] {
            assert!(NOTICE_TEXT.contains(name), "{name}");
            assert!(
                COMPONENTS
                    .iter()
                    .any(|(component, _)| component.contains(name)),
                "{name}",
            );
        }
    }

    #[test]
    fn engine_versions_fill_their_rows() {
        let updates = version_updates(Some(&EngineVersions {
            agent: "0.1.0".to_owned(),
            dockerd: Some("29.10.2".to_owned()),
            containerd: None,
            transport: None,
        }));
        assert_eq!(
            updates,
            [
                (AGENT, "0.1.0".to_owned()),
                (DOCKERD, "29.10.2".to_owned()),
                (CONTAINERD, UNKNOWN.to_owned()),
            ],
        );
        assert!(
            version_updates(None)
                .iter()
                .all(|(_, value)| value == NOT_RUNNING),
        );
    }
}
