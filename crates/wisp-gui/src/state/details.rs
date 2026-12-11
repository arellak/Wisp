use std::path::Path;

use wisp_core::{
    ByteSize, Config,
    config::{ReclaimMode, Theme},
    duration,
    resources::DEFAULT_MEMORY_MAX_MIN,
};
use wisp_ipc::PROTOCOL_VERSION;

use crate::{state::Connection, ui::KeyValue};

const NOT_CONNECTED: &str = "not connected";
pub const MEMORY_LIMIT: &str = "Memory limit";
const DEFAULT: &str = "(default)";

/// An unset `resources.memory_max` is half the VM's memory, which only the running engine knows.
pub fn default_memory_limit(effective: Option<u64>) -> String {
    match effective {
        Some(bytes) => format!("{} {DEFAULT}", ByteSize(bytes)),
        None => format!("half the VM's memory, at least {DEFAULT_MEMORY_MAX_MIN} {DEFAULT}"),
    }
}

pub fn is_default_memory_limit(value: &str) -> bool {
    value.ends_with(DEFAULT)
}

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

pub fn settings(config: &Config) -> Vec<KeyValue> {
    let resources = &config.resources;
    vec![
        entry(
            "Theme",
            match config.ui.theme {
                Theme::System => "system",
                Theme::Light => "light",
                Theme::Dark => "dark",
            },
        ),
        entry("Start engine on demand", yes_no(config.engine.lazy_start)),
        entry(
            "Idle shutdown",
            if config.engine.idle_shutdown_enabled() {
                duration::format(config.engine.idle_timeout)
            } else {
                "never".to_owned()
            },
        ),
        entry(
            MEMORY_LIMIT,
            resources
                .memory_max
                .map_or_else(|| default_memory_limit(None), |limit| limit.to_string()),
        ),
        entry(
            "CPU limit",
            resources
                .cpus
                .map_or_else(|| "none".to_owned(), |cpus| format!("{cpus} cores")),
        ),
        entry(
            "Memory reclaim",
            match resources.reclaim {
                ReclaimMode::Off => "off",
                ReclaimMode::Gentle => "gentle",
                ReclaimMode::Aggressive => "aggressive",
            },
        ),
        entry(
            "Manage docker context",
            yes_no(config.docker.manage_context),
        ),
    ]
}

pub fn about() -> Vec<KeyValue> {
    vec![
        entry("Version", wisp_core::VERSION),
        entry("Protocol", PROTOCOL_VERSION.to_string()),
        entry("Source", env!("CARGO_PKG_REPOSITORY")),
    ]
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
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

    #[test]
    fn settings_summarize_defaults() {
        let items = settings(&Config::default());
        assert_eq!(value(&items, "Theme"), "system");
        assert_eq!(value(&items, "Idle shutdown"), "5m");
        assert_eq!(
            value(&items, "Memory limit"),
            "half the VM's memory, at least 2GiB (default)",
        );
        assert_eq!(default_memory_limit(Some(4 << 30)), "4GiB (default)");
        assert!(is_default_memory_limit(&default_memory_limit(None)));
        let mut config = Config::default();
        config.resources.memory_max = Some("unlimited".parse().unwrap());
        assert_eq!(value(&settings(&config), "Memory limit"), "unlimited");
        config.resources.memory_max = Some("3GiB".parse().unwrap());
        let items = settings(&config);
        assert!(!is_default_memory_limit(value(&items, "Memory limit")));
        assert_eq!(value(&items, "Memory reclaim"), "gentle");
    }

    #[test]
    fn zero_idle_timeout_reads_never() {
        let mut config = Config::default();
        config.engine.idle_timeout = std::time::Duration::ZERO;
        assert_eq!(value(&settings(&config), "Idle shutdown"), "never");
    }
}
