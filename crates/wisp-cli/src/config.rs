//! `wisp config`: dotted keys such as `engine.idle_timeout` over the same structure as
//! config.toml. A running wispd reads, validates and writes the file; without one the CLI
//! edits the file itself.

use serde_json::{Map, Value};
use wisp_core::Config;

use crate::{
    output::{print, print_json},
    session::Session,
};

#[derive(Debug, thiserror::Error)]
pub enum ConfigKeyError {
    #[error("unknown setting `{0}`; see `wisp config get` for all settings")]
    Unknown(String),
    #[error("invalid value {value:?} for `{key}`: {message}")]
    Invalid {
        key: String,
        value: String,
        message: String,
    },
    #[error("cannot encode the settings: {0}")]
    Encode(#[from] serde_json::Error),
}

fn segments(key: &str) -> Result<Vec<&str>, ConfigKeyError> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(ConfigKeyError::Unknown(key.to_owned()));
    }
    Ok(parts)
}

/// An optional setting that is not set reads as `null`.
pub fn get(config: &Config, key: Option<&str>) -> Result<Value, ConfigKeyError> {
    let tree = serde_json::to_value(config)?;
    let Some(key) = key else {
        return Ok(tree);
    };
    let parts = segments(key)?;
    let mut value = &tree;
    for part in &parts {
        value = match value {
            Value::Object(map) => match map.get(*part) {
                Some(value) => value,
                None if is_unset_option(&tree, &parts) => return Ok(Value::Null),
                None => return Err(ConfigKeyError::Unknown(key.to_owned())),
            },
            _ => return Err(ConfigKeyError::Unknown(key.to_owned())),
        };
    }
    Ok(value.clone())
}

/// A key the settings leave out when it is unset: it reads `null` without complaint.
fn is_unset_option(tree: &Value, parts: &[&str]) -> bool {
    let mut probe = tree.clone();
    insert(&mut probe, parts, Value::Null);
    let mut unknown = false;
    let decoded: Result<Config, _> = serde_ignored::deserialize(&probe, |_| unknown = true);
    decoded.is_ok() && !unknown
}

/// `raw` is read as JSON when it parses (`true`, `2`, `["a"]`), else as a string, so
/// `4GiB` and `5m` need no quotes.
pub fn set(config: &Config, key: &str, raw: &str) -> Result<Config, ConfigKeyError> {
    let parts = segments(key)?;
    let mut candidates = Vec::new();
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        candidates.push(parsed);
    }
    candidates.push(Value::String(raw.to_owned()));
    let mut last_error = String::new();
    for candidate in candidates {
        let mut tree = serde_json::to_value(config)?;
        insert(&mut tree, &parts, candidate);
        let mut unknown = Vec::new();
        let decoded: Result<Config, _> =
            serde_ignored::deserialize(&tree, |path| unknown.push(path.to_string()));
        if !unknown.is_empty() {
            return Err(ConfigKeyError::Unknown(key.to_owned()));
        }
        match decoded {
            Ok(updated) => match updated.validate() {
                Ok(()) => return Ok(updated),
                Err(e) => last_error = e.to_string(),
            },
            Err(e) => last_error = e.to_string(),
        }
    }
    Err(ConfigKeyError::Invalid {
        key: key.to_owned(),
        value: raw.to_owned(),
        message: last_error,
    })
}

fn insert(tree: &mut Value, parts: &[&str], value: Value) {
    let Some((last, parents)) = parts.split_last() else {
        return;
    };
    let mut node = tree;
    for part in parents {
        if !node.is_object() {
            *node = Value::Object(Map::new());
        }
        let Value::Object(map) = node else {
            return;
        };
        node = map
            .entry((*part).to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if !node.is_object() {
        *node = Value::Object(Map::new());
    }
    if let Value::Object(map) = node {
        map.insert((*last).to_owned(), value);
    }
}

/// Scalars print bare; tables print as TOML like in config.toml.
pub fn render(value: &Value) -> String {
    match value {
        Value::String(text) => format!("{text}\n"),
        Value::Object(_) => toml::to_string_pretty(value).unwrap_or_else(|_| format!("{value}\n")),
        other => format!("{other}\n"),
    }
}

pub async fn load(session: &Session) -> anyhow::Result<Config> {
    if let Some(client) = session.connect().await? {
        return Ok(client.get_config().await?);
    }
    Ok(Config::load(&session.paths.config_file())?.config)
}

pub fn run_wsl(session: &Session, key: &str, value: &str, apply: bool) -> anyhow::Result<()> {
    use std::io::{IsTerminal, Write};
    use wisp_platform::wsl::settings;

    if session.distro.is_test()
        || session.endpoint_name.is_some()
        || std::env::var_os("WISP_HOME").is_some()
    {
        anyhow::bail!("shared WSL edits are unavailable for custom instances");
    }
    let edit = settings::Preview::new(key, value)?;
    println!(
        "This changes .wslconfig for ALL WSL 2 distros. Applying the setting requires a WSL restart. Running wsl --shutdown stops every distro. Wisp will not run it.",
    );
    println!("{}", edit.diff());
    if !apply {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!("review and confirm the change in an interactive terminal");
    }
    print!("Type APPLY to save this change for all distros, or press Enter to cancel. ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    let Some(confirmed) = edit.confirm(&answer) else {
        println!("No changes made.");
        return Ok(());
    };
    if let Some(backup) = settings::apply(confirmed)? {
        println!("Original saved at {}", backup.display());
    }
    println!("Saved .wslconfig. Restart WSL when all distros can safely stop.");
    Ok(())
}

pub async fn run_get(session: &Session, key: Option<&str>, json: bool) -> anyhow::Result<()> {
    let value = get(&load(session).await?, key)?;
    if json {
        return print_json(&value);
    }
    print(&render(&value));
    Ok(())
}

/// Changes the settings through a running wispd, or in the file without one. `change`
/// returns `None` to leave them as they are.
pub async fn modify<F>(session: &Session, change: F) -> anyhow::Result<Config>
where
    F: FnOnce(&Config) -> anyhow::Result<Option<Config>>,
{
    modify_settings(session, false, change).await
}

async fn modify_settings<F>(session: &Session, telemetry: bool, change: F) -> anyhow::Result<Config>
where
    F: FnOnce(&Config) -> anyhow::Result<Option<Config>>,
{
    let client = session.connect().await?;
    let current = match &client {
        Some(client) => client.get_config().await?,
        None => Config::load(&session.paths.config_file())?.config,
    };
    let Some(mut updated) = change(&current)? else {
        return Ok(current);
    };
    if !telemetry {
        updated.general.telemetry = current.general.telemetry;
    }
    match client {
        Some(client) if telemetry => client.set_config_with_telemetry(updated.clone()).await?,
        Some(client) => client.set_config(updated.clone()).await?,
        None => updated.save(&session.paths.config_file())?,
    }
    Ok(updated)
}

pub async fn run_set(session: &Session, key: &str, raw: &str) -> anyhow::Result<()> {
    let updated = modify_settings(session, key == "general.telemetry", |current| {
        Ok(Some(set(current, key, raw)?))
    })
    .await?;
    let shown = render(&get(&updated, Some(key))?);
    print(&format!("{key} = {shown}"));
    Ok(())
}

pub fn run_path(session: &Session) {
    print(&format!("{}\n", session.paths.config_file().display()));
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use wisp_core::{ByteSize, config::EngineTransport};

    use super::*;

    #[test]
    fn get_reads_scalars_and_tables() {
        let config = Config::default();
        assert_eq!(get(&config, Some("engine.idle_timeout")).unwrap(), "5m");
        assert_eq!(get(&config, Some("engine.lazy_start")).unwrap(), true);
        assert_eq!(
            render(&get(&config, Some("engine.transport")).unwrap()),
            "auto\n",
        );
        let engine = render(&get(&config, Some("engine")).unwrap());
        assert!(engine.contains("idle_timeout = \"5m\""), "{engine}");
        assert!(matches!(
            get(&config, Some("engine.nope")),
            Err(ConfigKeyError::Unknown(_)),
        ));
        assert!(matches!(
            get(&config, Some("engine..x")),
            Err(ConfigKeyError::Unknown(_)),
        ));
    }

    #[test]
    fn set_parses_values_by_the_field_type() {
        let config = Config::default();
        let config = set(&config, "resources.memory_max", "4GiB").unwrap();
        assert_eq!(config.resources.memory_max, Some(ByteSize::gib(4).into()));
        let config = set(&config, "resources.memory_max", "unlimited").unwrap();
        assert_eq!(
            config.resources.memory_max,
            Some(wisp_core::config::SizeLimit::Unlimited),
        );
        let config = set(&config, "engine.idle_timeout", "10m").unwrap();
        assert_eq!(config.engine.idle_timeout, Duration::from_secs(600));
        let config = set(&config, "engine.lazy_start", "false").unwrap();
        assert!(!config.engine.lazy_start);
        let config = set(&config, "engine.transport", "stdio").unwrap();
        assert_eq!(config.engine.transport, EngineTransport::Stdio);
        let config = set(&config, "resources.cpus", "2").unwrap();
        assert_eq!(config.resources.cpus, Some(2.0));
        let config = set(
            &config,
            "docker.daemon.registry-mirrors",
            r#"["https://mirror.gcr.io"]"#,
        )
        .unwrap();
        assert_eq!(
            get(&config, Some("docker.daemon.registry-mirrors")).unwrap(),
            serde_json::json!(["https://mirror.gcr.io"]),
        );
    }

    #[test]
    fn set_rejects_unknown_keys_and_invalid_values() {
        let config = Config::default();
        assert!(matches!(
            set(&config, "engine.idle_timeut", "5m"),
            Err(ConfigKeyError::Unknown(_)),
        ));
        assert!(matches!(
            set(&config, "resources.memory_max", "lots"),
            Err(ConfigKeyError::Invalid { .. }),
        ));
        let err = set(&config, "resources.memory_max", "16MiB").unwrap_err();
        assert!(err.to_string().contains("at least 512MiB"), "{err}");
    }

    /// GH-195.
    #[test]
    fn an_unset_optional_setting_reads_null_and_can_be_cleared() {
        let config = Config::default();
        assert_eq!(get(&config, Some("resources.cpus")).unwrap(), Value::Null);
        assert_eq!(render(&Value::Null), "null\n");
        let limited = set(&config, "resources.cpus", "2").unwrap();
        assert_eq!(get(&limited, Some("resources.cpus")).unwrap(), 2.0);
        let cleared = set(&limited, "resources.cpus", "null").unwrap();
        assert_eq!(cleared.resources.cpus, None);
        assert_eq!(get(&cleared, Some("resources.cpus")).unwrap(), Value::Null);
        for unknown in ["resources.cpu", "resources.cpus.x", "nope.cpus"] {
            assert!(
                matches!(get(&config, Some(unknown)), Err(ConfigKeyError::Unknown(_))),
                "{unknown}",
            );
        }
        for unknown in ["resources.cpu", "nope.cpus"] {
            assert!(
                matches!(set(&config, unknown, "2"), Err(ConfigKeyError::Unknown(_))),
                "{unknown}",
            );
        }
    }
}
