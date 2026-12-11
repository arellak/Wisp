use std::path::Path;

use wisp_ipc::PROTOCOL_VERSION;

use crate::{state::Connection, ui::KeyValue};

const NOT_CONNECTED: &str = "not connected";

fn entry(key: &str, value: impl Into<String>) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: value.into().into(),
    }
}

pub fn engine_details(connection: &Connection) -> Vec<KeyValue> {
    vec![
        entry(
            "Engine",
            connection
                .engine()
                .map_or_else(|| "unknown".to_owned(), ToString::to_string),
        ),
        entry(
            "wispd",
            connection.daemon_version().unwrap_or(NOT_CONNECTED),
        ),
    ]
}

pub struct Diagnostics<'a> {
    pub endpoint: &'a str,
    pub config_file: &'a Path,
    pub logs_dir: &'a Path,
}

pub fn diagnostics(connection: &Connection, context: &Diagnostics<'_>) -> Vec<KeyValue> {
    vec![
        entry("Control endpoint", context.endpoint),
        entry(
            "wispd version",
            connection.daemon_version().unwrap_or(NOT_CONNECTED),
        ),
        entry("Protocol", PROTOCOL_VERSION.to_string()),
        entry("Config file", context.config_file.display().to_string()),
        entry("Log directory", context.logs_dir.display().to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use wisp_core::EngineState;

    use super::*;

    fn value<'a>(items: &'a [KeyValue], key: &str) -> &'a str {
        items
            .iter()
            .find(|item| item.key == key)
            .map(|item| item.value.as_str())
            .unwrap()
    }

    #[test]
    fn engine_details_follow_the_connection() {
        let offline = engine_details(&Connection::Connecting);
        assert_eq!(value(&offline, "Engine"), "unknown");
        assert_eq!(value(&offline, "wispd"), NOT_CONNECTED);

        let online = engine_details(&Connection::Online {
            daemon_version: "0.1.0".to_owned(),
            engine: EngineState::Running,
        });
        assert_eq!(value(&online, "Engine"), "running");
        assert_eq!(value(&online, "wispd"), "0.1.0");
    }

    #[test]
    fn diagnostics_list_paths_and_endpoint() {
        let config_file = PathBuf::from("C:/wisp/config/config.toml");
        let logs_dir = PathBuf::from("C:/wisp/data/logs");
        let items = diagnostics(
            &Connection::Connecting,
            &Diagnostics {
                endpoint: r"\\.\pipe\wisp-test",
                config_file: &config_file,
                logs_dir: &logs_dir,
            },
        );
        assert_eq!(value(&items, "Control endpoint"), r"\\.\pipe\wisp-test");
        assert_eq!(
            value(&items, "Config file"),
            config_file.display().to_string(),
        );
        assert_eq!(value(&items, "Protocol"), PROTOCOL_VERSION.to_string());
    }
}
