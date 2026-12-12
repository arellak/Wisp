//! The `[docker.daemon]` editor: one row per top-level `daemon.json` key, values in JSON, and
//! the keys Wisp owns shown apart with their reasons.

use serde_json::{Map, Value};
use wisp_agent_proto::daemon::{
    self, DEFAULT_FIREWALL_BACKEND, DaemonConfigError, DaemonSettings, FirewallBackend, OwnedKey,
};

const EXEC_OPTS: &str = "exec-opts";
const FEATURES: &str = "features";
pub const FIREWALL_BACKEND: &str = "firewall-backend";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonRow {
    pub key: String,
    pub value: String,
}

impl DaemonRow {
    fn is_blank(&self) -> bool {
        self.key.trim().is_empty() && self.value.trim().is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowError {
    MissingKey,
    MissingValue,
    Null,
    Duplicate,
}

impl RowError {
    pub fn message(self) -> &'static str {
        match self {
            Self::MissingKey => "Enter a daemon.json key.",
            Self::MissingValue => "Enter a value.",
            Self::Null => "dockerd takes no null values; remove the row instead.",
            Self::Duplicate => "This key is already set above.",
        }
    }
}

/// What is wrong with the rows: per row, or for the table as a whole.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonErrors {
    pub rows: Vec<Option<String>>,
    pub table: Option<String>,
}

impl DaemonErrors {
    pub fn is_empty(&self) -> bool {
        self.table.is_none() && self.rows.iter().all(Option::is_none)
    }

    pub fn row(&self, index: usize) -> Option<&str> {
        self.rows.get(index).and_then(Option::as_deref)
    }
}

/// A row's value as the editor shows it: strings bare, unless the bare text would read back as
/// another JSON value, everything else as compact JSON.
pub fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) if serde_json::from_str::<Value>(text).is_err() => text.clone(),
        other => other.to_string(),
    }
}

/// The reverse of [`value_text`]: JSON when the text is JSON, otherwise a string.
pub fn parse_value(text: &str) -> Result<Value, RowError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(RowError::MissingValue);
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Null) => Err(RowError::Null),
        Ok(value) => Ok(value),
        Err(_) => Ok(Value::String(text.to_owned())),
    }
}

pub fn rows(settings: &DaemonSettings) -> Vec<DaemonRow> {
    let map = Map::from(settings.clone());
    let mut rows: Vec<DaemonRow> = map
        .iter()
        .map(|(key, value)| DaemonRow {
            key: key.clone(),
            value: value_text(value),
        })
        .collect();
    rows.sort_by(|a, b| a.key.cmp(&b.key));
    rows
}

fn is_firewall_row(row: &DaemonRow) -> bool {
    row.key.trim() == FIREWALL_BACKEND
}

/// The backend the rows select: dockerd's default while no row names a valid one.
pub fn firewall_backend(rows: &[DaemonRow]) -> FirewallBackend {
    rows.iter()
        .find(|row| is_firewall_row(row))
        .and_then(|row| parse_value(&row.value).ok())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or(DEFAULT_FIREWALL_BACKEND)
}

/// Writes `backend` into the `firewall-backend` row, or removes the row for `None`.
pub fn set_firewall_backend(rows: &mut Vec<DaemonRow>, backend: Option<FirewallBackend>) {
    let value = backend.map(|backend| {
        serde_json::to_value(backend)
            .as_ref()
            .map(value_text)
            .unwrap_or_default()
    });
    match (rows.iter().position(is_firewall_row), value) {
        (Some(index), Some(value)) => rows[index].value = value,
        (Some(index), None) => {
            rows.remove(index);
        }
        (None, Some(value)) => rows.push(DaemonRow {
            key: FIREWALL_BACKEND.to_owned(),
            value,
        }),
        (None, None) => {}
    }
}

/// The row a `daemon.json` error is about.
fn row_key(error: &DaemonConfigError) -> &str {
    match error {
        DaemonConfigError::Owned(OwnedKey::CgroupDriver) => EXEC_OPTS,
        DaemonConfigError::Owned(OwnedKey::ContainerdSnapshotter) => FEATURES,
        DaemonConfigError::Owned(owned) => owned.key(),
        DaemonConfigError::Invalid { key, .. } => key,
    }
}

/// Places an error from wisp-core's checks on the row it names, or on the table.
pub fn attribute(rows: &[DaemonRow], error: &DaemonConfigError, errors: &mut DaemonErrors) {
    let key = row_key(error);
    let message = error.to_string();
    match rows
        .iter()
        .position(|row| row.key.trim().eq_ignore_ascii_case(key))
    {
        Some(index) if errors.rows.get(index).is_some_and(Option::is_none) => {
            errors.rows[index] = Some(message);
        }
        Some(_) => {}
        None => errors.table = Some(message),
    }
}

/// Builds and checks the settings with wisp-agent-proto's typed parsing and owned-key rules.
pub fn settings(rows: &[DaemonRow]) -> Result<DaemonSettings, DaemonErrors> {
    let mut errors = DaemonErrors {
        rows: vec![None; rows.len()],
        table: None,
    };
    let mut map = Map::new();
    for (index, row) in rows.iter().enumerate() {
        if row.is_blank() {
            continue;
        }
        let key = row.key.trim();
        let failure = if key.is_empty() {
            Some(RowError::MissingKey)
        } else if map.contains_key(key) {
            Some(RowError::Duplicate)
        } else {
            match parse_value(&row.value) {
                Ok(value) => {
                    map.insert(key.to_owned(), value);
                    None
                }
                Err(error) => Some(error),
            }
        };
        errors.rows[index] = failure.map(|error| error.message().to_owned());
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let checked = DaemonSettings::try_from(map).and_then(|settings| settings.validated());
    checked.map_err(|error| {
        attribute(rows, &error, &mut errors);
        errors
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedRow {
    pub key: &'static str,
    pub value: String,
    pub reason: &'static str,
}

/// The keys Wisp sets itself, with the values it puts into `daemon.json`.
pub fn owned_rows() -> Vec<OwnedRow> {
    let merged = daemon::merge(&DaemonSettings::default()).unwrap_or_default();
    OwnedKey::ALL
        .iter()
        .map(|owned| OwnedRow {
            key: owned.key(),
            value: owned_value(*owned, &merged),
            reason: owned.reason(),
        })
        .collect()
}

fn owned_value(owned: OwnedKey, merged: &Map<String, Value>) -> String {
    let value = match owned {
        OwnedKey::CgroupDriver => merged
            .get(EXEC_OPTS)
            .and_then(Value::as_array)
            .and_then(|opts| opts.last())
            .cloned(),
        OwnedKey::ContainerdSnapshotter => merged
            .get(FEATURES)
            .and_then(|features| features.get("containerd-snapshotter"))
            .cloned(),
        other => merged.get(other.key()).cloned(),
    };
    value.as_ref().map(value_text).unwrap_or_default()
}

/// The `daemon.json` the engine would get, before wispd adds `host-gateway-ip`.
pub fn preview(settings: &DaemonSettings) -> String {
    daemon::render(settings).unwrap_or_else(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn row(key: &str, value: &str) -> DaemonRow {
        DaemonRow {
            key: key.to_owned(),
            value: value.to_owned(),
        }
    }

    #[test]
    fn values_round_trip_through_the_editor_text() {
        for value in [
            json!("json-file"),
            json!("true"),
            json!("5"),
            json!(true),
            json!(5),
            json!(["https://mirror.gcr.io"]),
            json!({"max-size": "20m"}),
        ] {
            assert_eq!(
                parse_value(&value_text(&value)),
                Ok(value.clone()),
                "{value}",
            );
        }
        assert_eq!(value_text(&json!("json-file")), "json-file");
        assert_eq!(value_text(&json!("5")), "\"5\"");
        assert_eq!(parse_value(" "), Err(RowError::MissingValue));
        assert_eq!(parse_value("null"), Err(RowError::Null));
    }

    #[test]
    fn rows_build_typed_settings() {
        let settings = settings(&[
            row("registry-mirrors", r#"["https://mirror.gcr.io"]"#),
            row("log-driver", "json-file"),
            row("", ""),
            row("mtu", "1400"),
        ])
        .unwrap();
        assert_eq!(
            settings.registry_mirrors.as_deref(),
            Some(&["https://mirror.gcr.io".to_owned()][..]),
        );
        assert_eq!(settings.log_driver.as_deref(), Some("json-file"));
        assert_eq!(settings.extra["mtu"], 1400);
        let shown = rows(&settings);
        assert_eq!(
            shown.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
            ["log-driver", "mtu", "registry-mirrors"],
        );
    }

    #[test]
    fn errors_land_on_their_rows() {
        let errors =
            settings(&[row("debug", "true"), row("", "1"), row("debug", "false")]).unwrap_err();
        assert_eq!(errors.row(0), None);
        assert_eq!(errors.row(1), Some(RowError::MissingKey.message()));
        assert_eq!(errors.row(2), Some(RowError::Duplicate.message()));

        let owned = settings(&[
            row("debug", "true"),
            row("Hosts", r#"["tcp://0.0.0.0:2375"]"#),
        ])
        .unwrap_err();
        assert_eq!(owned.row(0), None);
        assert!(owned.row(1).unwrap().contains("set by Wisp"), "{owned:?}");

        let driver =
            settings(&[row("exec-opts", r#"["Native.CgroupDriver=systemd"]"#)]).unwrap_err();
        assert!(driver.row(0).unwrap().contains("native.cgroupdriver"));

        let typed = settings(&[row("log-opts", r#"{"max-file": 3}"#)]).unwrap_err();
        assert!(typed.row(0).unwrap().contains("`log-opts`"), "{typed:?}");
    }

    #[test]
    fn owned_keys_show_wisps_values() {
        let owned = owned_rows();
        assert_eq!(owned.len(), OwnedKey::ALL.len());
        let value = |key: &str| {
            owned
                .iter()
                .find(|row| row.key == key)
                .map(|row| row.value.clone())
                .unwrap()
        };
        assert_eq!(value("data-root"), "/var/lib/docker");
        assert_eq!(value("cgroup-parent"), "/wisp/containers");
        assert_eq!(value("hosts"), r#"["unix:///var/run/docker.sock"]"#);
        assert_eq!(
            value(OwnedKey::CgroupDriver.key()),
            "native.cgroupdriver=cgroupfs",
        );
        assert_eq!(value(OwnedKey::ContainerdSnapshotter.key()), "false");
        assert!(owned.iter().all(|row| !row.reason.is_empty()));
    }

    #[test]
    fn the_firewall_row_follows_the_choice() {
        let mut rows = vec![row("debug", "true")];
        assert_eq!(firewall_backend(&rows), FirewallBackend::Iptables);
        set_firewall_backend(&mut rows, Some(FirewallBackend::Nftables));
        assert_eq!(rows[1], row("firewall-backend", "nftables"));
        assert_eq!(firewall_backend(&rows), FirewallBackend::Nftables);
        assert_eq!(
            settings(&rows).unwrap().firewall_backend,
            Some(FirewallBackend::Nftables),
        );

        set_firewall_backend(&mut rows, Some(FirewallBackend::Iptables));
        assert_eq!(rows[1].value, "iptables");
        set_firewall_backend(&mut rows, None);
        assert_eq!(rows, [row("debug", "true")]);
        set_firewall_backend(&mut rows, None);
        assert_eq!(rows.len(), 1);

        let typed = vec![row(" firewall-backend ", "\"nftables\"")];
        assert_eq!(firewall_backend(&typed), FirewallBackend::Nftables);
        let invalid = vec![row("firewall-backend", "pf")];
        assert_eq!(firewall_backend(&invalid), FirewallBackend::Iptables);
    }

    #[test]
    fn preview_renders_the_merged_file() {
        let text = preview(&DaemonSettings::default());
        assert!(text.contains("\"storage-driver\": \"overlay2\""), "{text}");
        assert!(
            text.contains("\"data-root\": \"/var/lib/docker\""),
            "{text}",
        );
    }
}
